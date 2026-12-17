//! One opt-in, one-file OBEX receive transaction. The desktop never sets
//! BlueZ's auto-accept option or takes over an already registered agent.
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use futures_util::StreamExt;
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::{mpsc, oneshot, watch};
use zbus::message::Header;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Proxy, interface};

use super::{CLEANUP_TIMEOUT, MAX_FILE_BYTES, OBEX, PROPERTIES, ROOT, TRANSFER, valid_address};

const SERVER: &str = "/org/bluez/obex/server";
const MANAGER: &str = "org.bluez.obex.AgentManager1";
const AGENT_PATH: &str = "/dev/bluet/ObexAgent";
const SESSION: &str = "org.bluez.obex.Session1";
const LISTEN_TIMEOUT: Duration = Duration::from_secs(120);
// BlueZ's agent method times out at 60 seconds. Return Rejected ourselves.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(45);
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct ReceiveRequest {
    pub local_address: String,
    pub peer_address: String,
    pub destination: PathBuf,
}

#[derive(Debug)]
pub enum ReceiveUpdate {
    Listening,
    Offer { name: String, size: u64 },
    Receiving,
    Finished(Result<PathBuf, String>),
}

pub struct IncomingTransfer {
    cancel: watch::Sender<bool>,
    approval: Option<oneshot::Sender<()>>,
    done: oneshot::Receiver<()>,
}

impl IncomingTransfer {
    pub fn approve(&mut self) -> bool {
        self.approval
            .take()
            .is_some_and(|approval| approval.send(()).is_ok())
    }

    pub fn cancel(&self) {
        let _ = self.cancel.send(true);
    }

    pub async fn cancel_and_wait(self) {
        self.cancel();
        let _ = self.done.await;
    }
}

pub fn start_receive(
    request: ReceiveRequest,
) -> Result<(IncomingTransfer, mpsc::UnboundedReceiver<ReceiveUpdate>), String> {
    let (cancel, cancelled) = watch::channel(false);
    let (approve, approval) = oneshot::channel();
    let (done_send, done) = oneshot::channel();
    let (updates, receive_updates) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("bluet-obex-receive".into())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(receive(request, cancelled, approval, &updates)),
                Err(error) => Err(format!("Could not start Bluetooth receive: {error}")),
            };
            let _ = updates.send(ReceiveUpdate::Finished(result));
            let _ = done_send.send(());
        })
        .map_err(|error| format!("Could not start Bluetooth receive: {error}"))?;
    Ok((
        IncomingTransfer {
            cancel,
            approval: Some(approve),
            done,
        },
        receive_updates,
    ))
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.obex.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
}

fn rejected() -> AgentError {
    AgentError::Rejected("Bluet did not approve this file.".into())
}

struct Staged {
    directory: TempDir,
    name: String,
    size: u64,
    path: OwnedObjectPath,
}

impl Staged {
    fn payload(&self) -> PathBuf {
        self.directory.path().join("incoming")
    }
}

struct ReceiveAgent {
    owner: String,
    request: ReceiveRequest,
    cancelled: watch::Receiver<bool>,
    stopped: watch::Sender<bool>,
    approval: Mutex<Option<oneshot::Receiver<()>>>,
    accepted: mpsc::Sender<Staged>,
    updates: mpsc::UnboundedSender<ReceiveUpdate>,
}

type Properties = HashMap<String, OwnedVariant>;

fn get_text<'a>(state: &'a Properties, key: &str) -> Option<&'a str> {
    state.get(key).and_then(|v| <&str>::try_from(v).ok())
}

fn get_u64(state: &Properties, key: &str) -> Option<u64> {
    state.get(key).and_then(|v| u64::try_from(v).ok())
}

fn approved_name(name: &str) -> bool {
    // Display and save the same single filename. Reject names the UI cannot
    // unambiguously present and names that aren't a visible basename.
    !name.is_empty()
        && name.len() <= 240
        && !name.starts_with('.')
        && name.trim() == name
        && !name.contains(['/', '\\'])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

async fn get_all(
    conn: &Connection,
    owner: &str,
    path: &OwnedObjectPath,
    iface: &str,
) -> zbus::Result<Properties> {
    Proxy::new(conn, owner, path, PROPERTIES)
        .await?
        .call("GetAll", &(iface,))
        .await
}

fn belongs_to_server(path: &str) -> bool {
    path.strip_prefix(SERVER)
        .is_some_and(|part| part.starts_with("/session") && part.len() > "/session".len())
}

impl ReceiveAgent {
    fn sender_is_service(&self, header: &Header<'_>) -> bool {
        header
            .sender()
            .is_some_and(|name| name.as_str() == self.owner)
    }
}

#[interface(name = "org.bluez.obex.Agent1")]
impl ReceiveAgent {
    async fn authorize_push(
        &self,
        path: OwnedObjectPath,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<String, AgentError> {
        if !self.sender_is_service(&header)
            || !belongs_to_server(path.as_str())
            || *self.cancelled.borrow()
            || *self.stopped.borrow()
        {
            return Err(rejected());
        }
        let (name, size, root) = tokio::time::timeout(CLEANUP_TIMEOUT, async {
            let transfer = get_all(connection, &self.owner, &path, TRANSFER)
                .await
                .ok()?;
            let name = get_text(&transfer, "Name")
                .filter(|name| approved_name(name))?
                .to_owned();
            let size = get_u64(&transfer, "Size").filter(|size| *size <= MAX_FILE_BYTES)?;
            let session =
                OwnedObjectPath::try_from(transfer.get("Session")?.try_clone().ok()?).ok()?;
            if !belongs_to_server(session.as_str())
                || !path
                    .as_str()
                    .strip_prefix(session.as_str())
                    .is_some_and(|part| part.starts_with("/transfer"))
            {
                return None;
            }
            let session = get_all(connection, &self.owner, &session, SESSION)
                .await
                .ok()?;
            if !get_text(&session, "Source")?.eq_ignore_ascii_case(&self.request.local_address)
                || !get_text(&session, "Destination")?
                    .eq_ignore_ascii_case(&self.request.peer_address)
            {
                return None;
            }
            Some((name, size, PathBuf::from(get_text(&session, "Root")?)))
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(rejected)?;

        if !root.is_absolute()
            || !root.is_dir()
            || self
                .request
                .destination
                .join(&name)
                .symlink_metadata()
                .is_ok()
        {
            return Err(rejected());
        }
        let approval = self
            .approval
            .lock()
            .map_err(|_| rejected())?
            .take()
            .ok_or_else(rejected)?;
        let mut cancelled = self.cancelled.clone();
        let mut stopped = self.stopped.subscribe();
        self.updates
            .send(ReceiveUpdate::Offer {
                name: name.clone(),
                size,
            })
            .map_err(|_| rejected())?;
        let approved = tokio::select! {
            biased;
            _ = cancelled.wait_for(|v| *v) => false,
            _ = stopped.wait_for(|v| *v) => false,
            answer = tokio::time::timeout(CONSENT_TIMEOUT, approval) => matches!(answer, Ok(Ok(()))),
        };
        if !approved {
            let _ = self.stopped.send(true);
            return Err(rejected());
        }
        let staged = Staged {
            directory: tempfile::Builder::new()
                .prefix(".bluet-receive-")
                .tempdir_in(root)
                .map_err(|_| {
                    let _ = self.stopped.send(true);
                    rejected()
                })?,
            name,
            size,
            path,
        };
        let target = staged.payload().to_str().ok_or_else(rejected)?.to_owned();
        self.accepted.send(staged).await.map_err(|_| rejected())?;
        Ok(target)
    }

    async fn cancel(&self, #[zbus(header)] header: Header<'_>) -> Result<(), AgentError> {
        if !self.sender_is_service(&header) {
            return Err(rejected());
        }
        let _ = self.stopped.send(true);
        Ok(())
    }

    async fn release(&self, #[zbus(header)] header: Header<'_>) -> Result<(), AgentError> {
        self.cancel(header).await
    }
}

async fn receive(
    mut request: ReceiveRequest,
    mut cancelled: watch::Receiver<bool>,
    approval: oneshot::Receiver<()>,
    updates: &mpsc::UnboundedSender<ReceiveUpdate>,
) -> Result<PathBuf, String> {
    if !valid_address(&request.local_address) || !valid_address(&request.peer_address) {
        return Err("The selected adapter or paired device is unavailable.".into());
    }
    request.destination = request
        .destination
        .canonicalize()
        .map_err(|e| format!("Could not open the save folder: {e}"))?;
    if !request.destination.is_dir() {
        return Err("Choose a folder to receive a file into.".into());
    }
    let connection = super::call(Connection::session(), &mut cancelled).await?;
    let bus = super::call(
        Proxy::new(
            &connection,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        ),
        &mut cancelled,
    )
    .await?;
    // Activate the supported daemon (if needed), then pin its unique owner
    // for all methods, signals and calls into the locally registered agent.
    let owner: String = match super::call(bus.call("GetNameOwner", &(OBEX,)), &mut cancelled).await
    {
        Ok(owner) => owner,
        Err(_) => {
            let _: u32 = super::call(
                bus.call("StartServiceByName", &(OBEX, 0u32)),
                &mut cancelled,
            )
            .await?;
            super::call(bus.call("GetNameOwner", &(OBEX,)), &mut cancelled).await?
        }
    };
    let manager = super::call(
        Proxy::new(&connection, owner.as_str(), ROOT, MANAGER),
        &mut cancelled,
    )
    .await?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(owner.as_str())
        .path_namespace(SERVER)
        .interface(PROPERTIES)
        .member("PropertiesChanged")
        .arg(0, TRANSFER)
        .build()
        .map_err(|e| e.to_string())?;
    let mut changes = super::call(
        MessageStream::for_match_rule(rule, &connection, None),
        &mut cancelled,
    )
    .await?;
    let (accepted, mut accepted_rx) = mpsc::channel(1);
    let (stopped, mut stopped_rx) = watch::channel(false);
    let agent = ReceiveAgent {
        owner: owner.clone(),
        request: request.clone(),
        cancelled: cancelled.clone(),
        stopped,
        approval: Mutex::new(Some(approval)),
        accepted,
        updates: updates.clone(),
    };
    super::call(
        connection.object_server().at(AGENT_PATH, agent),
        &mut cancelled,
    )
    .await?;
    let agent_path: OwnedObjectPath = AGENT_PATH
        .try_into()
        .expect("static application object path");
    super::call(manager.call::<_, _, ()>("RegisterAgent", &(&agent_path,)), &mut cancelled)
        .await.map_err(|e| format!("Cannot listen for files. Close any other Bluetooth receiving app, and check that BlueZ OBEX is installed. {e}"))?;
    let result = async {
        updates.send(ReceiveUpdate::Listening).map_err(|_| "The receive dialog closed.".to_owned())?;
        let staged = tokio::select! {
            biased;
            _ = cancelled.wait_for(|v| *v) => return Err("Receive canceled.".into()),
            _ = stopped_rx.wait_for(|v| *v) => return Err("The file offer was declined or expired.".into()),
            path = tokio::time::timeout(LISTEN_TIMEOUT, accepted_rx.recv()) => path
                .ok().flatten().ok_or("No file was approved in time.")?,
        };
        let _ = updates.send(ReceiveUpdate::Receiving);
        let success = tokio::select! {
            biased;
            _ = cancelled.wait_for(|v| *v) => Err("Receive canceled.".into()),
            _ = stopped_rx.wait_for(|v| *v) => Err("The file offer was canceled.".into()),
            result = tokio::time::timeout(RECEIVE_TIMEOUT, wait_for_completion(&staged, &mut changes)) => {
                result.unwrap_or_else(|_| Err("Bluetooth receive timed out.".into()))
            },
        };
        if success.is_err() {
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, async {
                let proxy = Proxy::new(&connection, owner.as_str(), &staged.path, TRANSFER).await?;
                proxy.call::<_, _, ()>("Cancel", &()).await
            }).await;
        }
        success?;
        if *cancelled.borrow() || *stopped_rx.borrow() {
            return Err("Receive canceled before saving.".into());
        }
        publish(&staged, &request.destination)
    }.await;
    let _ = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        manager.call::<_, _, ()>("UnregisterAgent", &(&agent_path,)),
    )
    .await;
    result
}

async fn wait_for_completion(staged: &Staged, changes: &mut MessageStream) -> Result<(), String> {
    while let Some(message) = changes.next().await {
        let message = message.map_err(|e| format!("Bluetooth receive stopped: {e}"))?;
        if message
            .header()
            .path()
            .is_none_or(|path| path.as_str() != staged.path.as_str())
        {
            continue;
        }
        let Ok((interface, state, _)) = message
            .body()
            .deserialize::<(String, Properties, Vec<String>)>()
        else {
            continue;
        };
        if interface != TRANSFER {
            continue;
        }
        if get_u64(&state, "Transferred").is_some_and(|bytes| bytes > staged.size) {
            return Err("The transfer exceeded the approved file size.".into());
        }
        match get_text(&state, "Status") {
            Some("complete") => return Ok(()),
            None | Some("queued" | "active" | "suspended") => (),
            _ => return Err("Bluetooth did not finish receiving the file.".into()),
        }
    }
    Err("The Bluetooth service stopped receiving files.".into())
}

fn publish(staged: &Staged, destination: &Path) -> Result<PathBuf, String> {
    let payload = staged.payload();
    let source_fd = rustix::fs::open(
        payload.as_path(),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| format!("Could not open the staged file: {e}"))?;
    let source = std::fs::File::from(source_fd);
    let info = source.metadata().map_err(|e| e.to_string())?;
    if !info.is_file() || info.len() != staged.size {
        return Err("The received file did not match the approved size.".into());
    }
    let target = destination.join(&staged.name);
    let mut temporary = NamedTempFile::new_in(destination)
        .map_err(|e| format!("Could not write to the selected folder: {e}"))?;
    let copied = std::io::copy(&mut source.take(staged.size + 1), &mut temporary)
        .map_err(|e| e.to_string())?;
    if copied != staged.size {
        return Err("The received file changed before it could be saved.".into());
    }
    temporary
        .flush()
        .and_then(|()| temporary.as_file().sync_data())
        .map_err(|e| format!("Could not save the received file: {e}"))?;
    temporary.persist_noclobber(&target).map_err(|e| {
        format!(
            "Could not save the received file without replacing another file: {}",
            e.error
        )
    })?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_uses_a_visible_plain_filename() {
        assert!(approved_name("notes – コピー.txt"));
        assert!(!approved_name(""));
        assert!(!approved_name(".hidden"));
        assert!(!approved_name(" notes.txt "));
        assert!(!approved_name("subfolder/notes.txt"));
        assert!(!approved_name("two\nlines.txt"));
    }

    #[test]
    fn incorrect_byte_count_never_becomes_a_saved_file() {
        let dir = tempfile::tempdir().unwrap();
        let staged = Staged {
            directory: tempfile::tempdir().unwrap(),
            name: "test.txt".into(),
            size: 4,
            path: "/org/bluez/obex/server/session1/transfer1"
                .try_into()
                .unwrap(),
        };
        std::fs::write(staged.payload(), b"short").unwrap();
        assert!(
            publish(&staged, dir.path())
                .unwrap_err()
                .contains("approved size")
        );
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }
}
