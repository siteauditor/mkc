//! The local channel between the running agent and the CLI.
//!
//! On Linux it is a Unix socket in the user's runtime directory, and the agent answers only
//! processes of the same user. On Windows it is a named pipe whose access list names this user
//! alone, and which refuses remote clients. A connection carries one request and one response,
//! each a line of JSON. Holding the endpoint also keeps a second agent from starting.
//!
//! mkc run by its Windows service has a pipe per session instead, open to the system account,
//! administrators and the session's signed-in user. Each request there says whether its client
//! was privileged, the system account or an elevated administrator, for the requests that change
//! whom mkc trusts.

use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::pairing::{NearbyMachine, PairState};
use crate::status::Status;

/// What the CLI asks of the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "request")]
pub enum Request {
    /// Report the agent's state.
    Status,
    /// Read the settings again and start over with them.
    Reload,
    /// Stop the agent.
    Stop,
    /// Show a pairing code, which one machine may then use to pair with this one.
    PairOpen,
    /// Report how pairing goes.
    PairPoll,
    /// Stop showing the pairing code.
    PairClose,
    /// List the machines running mkc on the local network.
    Nearby,
    /// Move the peer `name` beyond `edge`. A peer already there takes `name`'s old edge.
    PeerSetEdge { name: String, edge: String },
    /// Stop trusting the peer `name`.
    PeerRemove { name: String },
    /// Trust the peer with the key `fingerprint`, as `name`, beyond `edge`, reached at `address`
    /// if given.
    PeerAdd {
        name: String,
        fingerprint: String,
        edge: String,
        address: Option<String>,
    },
    /// Open the settings window as the signed-in user, or bring the open one forward.
    OpenSettings,
    /// Keep the pointer on this machine (`Some(true)`), let it cross again (`Some(false)`), or
    /// switch between the two (`None`).
    Lock { on: Option<bool> },
    /// Send the pointer to the paired machine `name` at once.
    SwitchTo { name: String },
    /// Change this machine's own settings. A missing value stays as it is.
    SettingsSet {
        /// This machine's name, as its peers see it.
        name: Option<String>,
        /// The keys that bring the pointer back, as W3C key codes.
        release_keys: Option<Vec<String>>,
        /// Whether mkc announces itself and looks for others on the local network.
        discovery: Option<bool>,
        /// Pixels at each end of an edge kept from crossing.
        #[serde(default)]
        corner: Option<u32>,
        /// How long the pointer must push against an edge before it crosses, in ms.
        #[serde(default)]
        delay_ms: Option<u32>,
        /// Whether this machine locks its screen when a paired one locks its own.
        #[serde(default)]
        lock_together: Option<bool>,
    },
    /// Line the peer `name`'s screen up with this one's: `stretch`, `start`, `center` or `end`.
    PeerAlign { name: String, align: String },
    /// Set the hotkey `target`, `lock`, `next` or a peer's name, to `keys` held together, as W3C
    /// key codes; none clears it.
    Hotkey { target: String, keys: Vec<String> },
    /// Change how this machine shares the clipboard: whether at all, and the largest copy, in
    /// MB. A missing value stays as it is.
    ClipboardSet {
        share: Option<bool>,
        max_mb: Option<u32>,
    },
    /// Pair with a machine that shows `code`: the nearby machine `fingerprint`, or the one at
    /// `address`. Seen from this machine, it sits beyond `edge`.
    PairJoin {
        fingerprint: Option<String>,
        address: Option<String>,
        code: String,
        edge: String,
    },
}

impl Request {
    /// How long the CLI waits for the answer: joining a pairing dials and runs the exchange.
    fn patience(&self) -> Duration {
        match self {
            Self::PairJoin { .. } => Duration::from_secs(40),
            _ => PATIENCE,
        }
    }
}

/// The agent's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "response")]
pub enum Response {
    Status(Box<Status>),
    Done,
    Error {
        message: String,
    },
    /// The code shown, and for how many seconds it works.
    PairOpened {
        code: String,
        seconds: u64,
    },
    Pairing(PairState),
    Nearby {
        machines: Vec<NearbyMachine>,
    },
}

/// A request waiting for the agent's answer.
#[derive(Debug)]
pub struct Incoming {
    pub request: Request,
    pub reply: oneshot::Sender<Response>,
    /// The client may change whom mkc trusts. Always true but on the service's pipe, which
    /// anyone signed in to the session may reach.
    pub privileged: bool,
}

/// Another agent holds the endpoint.
#[derive(Debug)]
pub struct AlreadyRunning;

impl fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("mkc is already running for this user; see `mkc status`, or `mkc stop` it")
    }
}

impl std::error::Error for AlreadyRunning {}

/// The longest request or response accepted.
const LINE_LIMIT: u64 = 64 * 1024;
/// How long the CLI waits for the agent's answer.
const PATIENCE: Duration = Duration::from_secs(5);

/// Serves one connection: reads a request, passes it to the agent and writes its answer.
/// `privileged` tells, once the request has arrived, whether its client is privileged.
async fn handle<S: AsyncRead + AsyncWrite>(
    stream: S,
    requests: mpsc::Sender<Incoming>,
    privileged: impl FnOnce() -> bool,
) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut line = String::new();
    let mut reader = BufReader::new(reader.take(LINE_LIMIT));
    let read = reader.read_line(&mut line);
    if !matches!(tokio::time::timeout(PATIENCE, read).await, Ok(Ok(_))) {
        return;
    }
    // A pipe's client can be told only after it has sent something.
    let privileged = privileged();
    let response = match serde_json::from_str::<Request>(&line) {
        Ok(request) => {
            let (reply, answer) = oneshot::channel();
            let incoming = Incoming {
                request,
                reply,
                privileged,
            };
            if requests.send(incoming).await.is_err() {
                return;
            }
            match answer.await {
                Ok(response) => response,
                Err(_) => return,
            }
        }
        Err(err) => Response::Error {
            message: format!("an unreadable request: {err}"),
        },
    };
    if let Ok(mut text) = serde_json::to_string(&response) {
        text.push('\n');
        let _ = writer.write_all(text.as_bytes()).await;
        let _ = writer.shutdown().await;
    }
}

/// Sends one request on a connected stream and reads the answer.
async fn exchange<S: AsyncRead + AsyncWrite>(stream: S, request: &Request) -> Result<Response> {
    let conversation = async {
        let (reader, mut writer) = tokio::io::split(stream);
        let mut text = serde_json::to_string(request)?;
        text.push('\n');
        writer.write_all(text.as_bytes()).await?;
        writer.flush().await?;
        let mut line = String::new();
        BufReader::new(reader.take(LINE_LIMIT))
            .read_line(&mut line)
            .await?;
        anyhow::Ok(serde_json::from_str(&line).context("an unreadable answer from the agent")?)
    };
    tokio::time::timeout(request.patience(), conversation)
        .await
        .context("the agent did not answer")?
}

pub use imp::{Endpoint, Server, ask};
#[cfg(windows)]
pub use imp::{ask_session, stop_user_agent};

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    use anyhow::{Context, Result, bail};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::{AlreadyRunning, Incoming, Request, Response, exchange, handle};

    /// `$XDG_RUNTIME_DIR/mkc/agent.sock`: a directory only this user can enter.
    fn path() -> Result<PathBuf> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .context("$XDG_RUNTIME_DIR is not set, so mkc has nowhere private for its socket")?;
        Ok(PathBuf::from(runtime).join("mkc").join("agent.sock"))
    }

    /// The bound endpoint, not yet serving.
    pub struct Server {
        listener: UnixListener,
        path: PathBuf,
        owner: u32,
    }

    impl Server {
        /// Takes the endpoint, unless another agent answers on it. Only Windows has a service.
        pub async fn bind(system: bool) -> Result<Self> {
            if system {
                bail!("mkc runs as a service only on Windows");
            }
            Self::bind_at(path()?).await
        }

        pub(super) async fn bind_at(path: PathBuf) -> Result<Self> {
            let dir = path.parent().context("the socket path has no directory")?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("creating {}", dir.display()))?;
            let owner = fs::metadata(dir)?.uid();
            if path.exists() {
                if UnixStream::connect(&path).await.is_ok() {
                    return Err(AlreadyRunning.into());
                }
                // Left behind by an agent that did not stop cleanly.
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            }
            let listener = UnixListener::bind(&path)
                .with_context(|| format!("listening on {}", path.display()))?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Self {
                listener,
                path,
                owner,
            })
        }

        /// Answers connections from this user, passing their requests on.
        pub fn serve(self, requests: mpsc::Sender<Incoming>) -> Endpoint {
            let Self {
                listener,
                path,
                owner,
            } = self;
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let same_user = stream
                        .peer_cred()
                        .is_ok_and(|credentials| credentials.uid() == owner);
                    if same_user {
                        tokio::spawn(handle(stream, requests.clone(), || true));
                    }
                }
            });
            Endpoint { path, task }
        }
    }

    /// The served endpoint; dropping it stops serving and removes the socket.
    pub struct Endpoint {
        path: PathBuf,
        task: JoinHandle<()>,
    }

    impl Endpoint {
        pub fn describe(&self) -> String {
            self.path.display().to_string()
        }
    }

    impl Drop for Endpoint {
        fn drop(&mut self) {
            self.task.abort();
            let _ = fs::remove_file(&self.path);
        }
    }

    /// Asks the running agent, or returns `None` when none runs.
    pub async fn ask(request: &Request) -> Result<Option<Response>> {
        ask_at(&path()?, request).await
    }

    pub(super) async fn ask_at(
        path: &std::path::Path,
        request: &Request,
    ) -> Result<Option<Response>> {
        let stream = match UnixStream::connect(path).await {
            Ok(stream) => stream,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(err) => bail!("reaching the agent at {}: {err}", path.display()),
        };
        exchange(stream, request).await.map(Some)
    }
}

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    use std::os::windows::io::{AsRawHandle, IntoRawHandle};

    use anyhow::{Context, Result, bail};
    use mkc_platform_windows::security::{
        ADMINISTRATORS, PipeSecurity, SYSTEM, current_session, open_pipe_client,
        pipe_client_privileged, pipe_owner, session_user_sid, user_sid,
    };
    use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::{AlreadyRunning, Incoming, Request, Response, exchange, handle};

    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_PIPE_BUSY: i32 = 231;

    /// A pipe per user, so that each signed-in user's agent has its own.
    fn name() -> Result<String> {
        Ok(format!(r"\\.\pipe\mkc-agent-{}", user_sid()?))
    }

    /// The pipe of mkc run by the service in `session`.
    fn system_name(session: u32) -> String {
        format!(r"\\.\pipe\mkc-system-{session}")
    }

    fn create(
        name: &str,
        security: &PipeSecurity,
        first: bool,
    ) -> std::io::Result<NamedPipeServer> {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true);
        // SAFETY: the security attributes stay valid while `security` lives, and Windows copies
        // the descriptor into the pipe as it creates it.
        unsafe { options.create_with_security_attributes_raw(name, security.attributes()) }
    }

    /// The bound endpoint, not yet serving.
    pub struct Server {
        name: String,
        security: PipeSecurity,
        first: NamedPipeServer,
        /// The service's pipe, whose clients differ in privilege.
        system: bool,
    }

    impl Server {
        /// Takes the endpoint, unless another agent answers on it: this user's, or with
        /// `system`, the service's for this session.
        pub async fn bind(system: bool) -> Result<Self> {
            let (name, security) = if system {
                let session = current_session()?;
                let user = session_user_sid(session);
                (
                    system_name(session),
                    PipeSecurity::system_agent(user.as_deref()),
                )
            } else {
                (name()?, PipeSecurity::current_user())
            };
            let security = security.context("securing the agent's pipe")?;
            match create(&name, &security, true) {
                Ok(first) => Ok(Self {
                    name,
                    security,
                    first,
                    system,
                }),
                Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                    if ask(&Request::Status).await.ok().flatten().is_some() {
                        return Err(AlreadyRunning.into());
                    }
                    bail!("another program holds mkc's pipe {name}")
                }
                Err(err) => Err(err).with_context(|| format!("creating the pipe {name}")),
            }
        }

        /// Answers connections, passing their requests on.
        pub fn serve(self, requests: mpsc::Sender<Incoming>) -> Endpoint {
            let Self {
                name,
                security,
                first,
                system,
            } = self;
            let described = name.clone();
            let task = tokio::spawn(async move {
                let mut listening = first;
                loop {
                    if listening.connect().await.is_err() {
                        continue;
                    }
                    // A fresh instance takes the next client while this one is answered.
                    let next = loop {
                        match create(&name, &security, false) {
                            Ok(next) => break next,
                            Err(err) => {
                                crate::log::log(format!(
                                    "making another instance of {name}: {err}"
                                ));
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        }
                    };
                    let connected = std::mem::replace(&mut listening, next);
                    let raw = connected.as_raw_handle() as isize;
                    // On this user's own pipe every client is this user.
                    let privileged = move || !system || pipe_client_privileged(raw);
                    tokio::spawn(handle(connected, requests.clone(), privileged));
                }
            });
            Endpoint {
                name: described,
                task,
            }
        }
    }

    /// The served endpoint; dropping it stops serving.
    pub struct Endpoint {
        name: String,
        task: JoinHandle<()>,
    }

    impl Endpoint {
        pub fn describe(&self) -> String {
            self.name.clone()
        }
    }

    impl Drop for Endpoint {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// The accounts that may serve the service's pipe.
    const SERVICE_OWNERS: [&str; 2] = [SYSTEM, ADMINISTRATORS];

    /// Asks the running agent, or returns `None` when none runs: the service's in this session,
    /// else this user's own. A service pipe this user may not open, or that someone else made,
    /// is not mkc's service here.
    pub async fn ask(request: &Request) -> Result<Option<Response>> {
        if let Ok(session) = current_session()
            && let Ok(Some(response)) =
                ask_pipe(&system_name(session), &SERVICE_OWNERS, request).await
        {
            return Ok(Some(response));
        }
        let user = user_sid()?;
        ask_pipe(&name()?, &[user.as_str(), ADMINISTRATORS], request).await
    }

    /// Asks the user `sid`'s own mkc to stop, as the service's mkc does when it starts in that
    /// user's session: the two would contend for the port and the input.
    pub async fn stop_user_agent(sid: &str) -> Result<Option<Response>> {
        ask_pipe(
            &format!(r"\\.\pipe\mkc-agent-{sid}"),
            &[sid, ADMINISTRATORS],
            &Request::Stop,
        )
        .await
    }

    /// Asks the agent the service runs in `session`, or returns `None` when none runs.
    pub async fn ask_session(session: u32, request: &Request) -> Result<Option<Response>> {
        ask_pipe(&system_name(session), &SERVICE_OWNERS, request).await
    }

    /// Asks the agent on the pipe `name`, which one of `owners` must have made: anyone may make
    /// a pipe of any name that does not exist yet, to answer in mkc's place.
    async fn ask_pipe(name: &str, owners: &[&str], request: &Request) -> Result<Option<Response>> {
        let mut attempts = 0;
        let handle = loop {
            match open_pipe_client(name) {
                Ok(handle) => break handle,
                Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => return Ok(None),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 40 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(err) => bail!("reaching mkc on {name}: {err}"),
            }
        };
        let owner = pipe_owner(handle.as_raw_handle() as isize);
        if !owner
            .as_deref()
            .is_some_and(|owner| owners.contains(&owner))
        {
            bail!(
                "another program, run by {}, holds mkc's pipe {name}; restarting the PC ends it",
                owner.as_deref().unwrap_or("an unknown account")
            );
        }
        // SAFETY: the handle is a pipe client opened for overlapped use, owned here alone and
        // handed over whole.
        let client = unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle()) }
            .context("waiting on mkc's pipe")?;
        exchange(client, request).await.map(Some)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use tokio::sync::mpsc;

    use super::imp::ask_at;
    use super::{AlreadyRunning, Request, Response, Server};

    #[tokio::test]
    async fn the_cli_reaches_the_agent_and_a_second_agent_is_refused() {
        let runtime = std::env::temp_dir().join(format!("mkc-ipc-{}", std::process::id()));
        let socket = runtime.join("mkc").join("agent.sock");
        let ask = |request| {
            let socket = socket.clone();
            async move { ask_at(&socket, &request).await.unwrap() }
        };
        assert_eq!(ask(Request::Status).await, None);

        let (requests, mut incoming) = mpsc::channel(4);
        let endpoint = Server::bind_at(socket.clone())
            .await
            .unwrap()
            .serve(requests);
        let agent = tokio::spawn(async move {
            let request = incoming.recv().await.unwrap();
            assert_eq!(request.request, Request::Reload);
            request.reply.send(Response::Done).unwrap();
        });
        assert_eq!(ask(Request::Reload).await, Some(Response::Done));
        agent.await.unwrap();

        let refused = Server::bind_at(socket.clone())
            .await
            .err()
            .expect("a second agent must not start");
        assert!(
            refused.downcast_ref::<AlreadyRunning>().is_some(),
            "{refused:#}"
        );

        // Stopping removes the socket, so the next agent starts cleanly.
        drop(endpoint);
        assert_eq!(ask(Request::Status).await, None);
        std::fs::remove_dir_all(runtime).unwrap();
    }
}
