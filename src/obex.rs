//! User-initiated outgoing Object Push, separate from the BlueZ system bus.
//! One transaction owns its D-Bus connection and one session. Dropping the
//! UI handle requests cancellation; receiving has its own opt-in agent.
pub mod inbound;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot, watch};
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Proxy, Variant};

const OBEX: &str = "org.bluez.obex";
const ROOT: &str = "/org/bluez/obex";
const CLIENT: &str = "org.bluez.obex.Client1";
const PUSH: &str = "org.bluez.obex.ObjectPush1";
const TRANSFER: &str = "org.bluez.obex.Transfer1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const METHOD_TIMEOUT: Duration = Duration::from_secs(30);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_TRANSFER: Duration = Duration::from_secs(900);
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct SendRequest {
    pub local_address: String,
    pub remote_address: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransferUpdate {
    Sending { bytes: u64, total: u64 },
    Finished(Result<(), String>),
}

pub struct OutgoingTransfer {
    canceled: watch::Sender<bool>,
    done: oneshot::Receiver<()>,
}

impl OutgoingTransfer {
    pub fn cancel(&self) {
        let _ = self.canceled.send(true);
    }

    pub async fn cancel_and_wait(self) {
        self.cancel();
        let _ = self.done.await;
    }
}

pub fn start_send(
    request: SendRequest,
) -> Result<(OutgoingTransfer, mpsc::UnboundedReceiver<TransferUpdate>), String> {
    let (canceled, cancel_rx) = watch::channel(false);
    let (done_tx, done) = oneshot::channel();
    let (updates, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("bluet-obex".into())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(send_file(request, cancel_rx, &updates)),
                Err(error) => Err(format!("Could not start file transfer: {error}")),
            };
            let _ = updates.send(TransferUpdate::Finished(result));
            let _ = done_tx.send(());
        })
        .map_err(|error| format!("Could not start file transfer: {error}"))?;
    Ok((OutgoingTransfer { canceled, done }, rx))
}

fn valid_address(address: &str) -> bool {
    address.len() == 17
        && address
            .split(':')
            .all(|group| group.len() == 2 && group.as_bytes().iter().all(u8::is_ascii_hexdigit))
}

fn prepare(request: &SendRequest) -> Result<(String, u64), String> {
    if !valid_address(&request.local_address) || !valid_address(&request.remote_address) {
        return Err("The adapter or device address is unavailable.".into());
    }
    let path = request
        .path
        .canonicalize()
        .map_err(|error| format!("Could not open the selected file: {error}"))?;
    let info = path
        .metadata()
        .map_err(|error| format!("Could not read the selected file: {error}"))?;
    if !info.is_file() || info.len() > MAX_FILE_BYTES {
        return Err("Choose one regular file no larger than 64 MB.".into());
    }
    Ok((
        path.to_str()
            .ok_or("The selected file path is not valid Unicode.")?
            .to_owned(),
        info.len(),
    ))
}

async fn call<T>(
    operation: impl std::future::Future<Output = zbus::Result<T>>,
    canceled: &mut watch::Receiver<bool>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = canceled.wait_for(|value| *value) => Err("File transfer canceled.".into()),
        result = tokio::time::timeout(METHOD_TIMEOUT, operation) => {
            result
                .map_err(|_| "Bluetooth file transfer did not respond in time.".to_string())?
                .map_err(|error| format!("Bluetooth file transfer failed: {error}"))
        },
    }
}

async fn send_file(
    request: SendRequest,
    mut canceled: watch::Receiver<bool>,
    updates: &mpsc::UnboundedSender<TransferUpdate>,
) -> Result<(), String> {
    let (file, total) = prepare(&request)?;
    let connection = call(Connection::session(), &mut canceled).await?;
    let client = call(Proxy::new(&connection, OBEX, ROOT, CLIENT), &mut canceled).await?;
    let options = HashMap::from([
        ("Target", Variant::from("opp")),
        ("Source", Variant::from(request.local_address.as_str())),
    ]);
    let session = call(
        client.call::<_, _, OwnedObjectPath>(
            "CreateSession",
            &(request.remote_address.as_str(), options),
        ),
        &mut canceled,
    )
    .await?;
    let transfer = async {
        // BlueZ can emit a terminal status and immediately remove the transfer
        // object. Match this exact session and daemon before asking it to send,
        // so even tiny files cannot finish during setup and lose their result.
        let bus = call(
            Proxy::new(
                &connection,
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
            ),
            &mut canceled,
        )
        .await?;
        let owner: String = call(bus.call("GetNameOwner", &(OBEX,)), &mut canceled).await?;
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(owner.as_str())
            .path_namespace(session.as_str())
            .interface(PROPERTIES)
            .member("PropertiesChanged")
            .arg(0, TRANSFER)
            .build()
            .map_err(|error| format!("Could not monitor the Bluetooth transfer: {error}"))?;
        let mut changes = call(
            MessageStream::for_match_rule(rule, &connection, None),
            &mut canceled,
        )
        .await?;
        let push = call(
            Proxy::new(&connection, owner.as_str(), &session, PUSH),
            &mut canceled,
        )
        .await?;
        let (path, initial) = call(
            push.call::<_, _, (OwnedObjectPath, HashMap<String, OwnedVariant>)>(
                "SendFile",
                &(file.as_str(),),
            ),
            &mut canceled,
        )
        .await?;
        let result = tokio::time::timeout(
            MAX_TRANSFER,
            monitor(&mut changes, &path, initial, &mut canceled, updates, total),
        )
        .await
        .unwrap_or_else(|_| Err("Bluetooth file transfer timed out.".into()));
        if result.is_err() {
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, async {
                let transfer = Proxy::new(&connection, owner.as_str(), path, TRANSFER).await?;
                transfer.call::<_, _, ()>("Cancel", &()).await
            })
            .await;
        }
        result
    }
    .await;
    // RemoveSession releases ownership even on monitor errors, explicit
    // cancellation, and if the reverse side already canceled the transfer.
    let _ = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        client.call::<_, _, ()>("RemoveSession", &(session,)),
    )
    .await;
    transfer
}

async fn monitor(
    changes: &mut MessageStream,
    path: &OwnedObjectPath,
    mut state: HashMap<String, OwnedVariant>,
    canceled: &mut watch::Receiver<bool>,
    updates: &mpsc::UnboundedSender<TransferUpdate>,
    total: u64,
) -> Result<(), String> {
    let mut last = None;
    loop {
        match state
            .get("Status")
            .and_then(|value| <&str>::try_from(value).ok())
        {
            Some("complete") => return Ok(()),
            Some("error") => {
                return Err("The receiving device did not complete the transfer.".into());
            }
            None | Some("queued" | "active" | "suspended") => {}
            _ => return Err("The Bluetooth service returned an unknown transfer status.".into()),
        }
        let bytes = state
            .get("Transferred")
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or(0)
            .min(total);
        if last != Some(bytes) {
            let _ = updates.send(TransferUpdate::Sending { bytes, total });
            last = Some(bytes);
        }

        let message = tokio::select! {
            biased;
            _ = canceled.wait_for(|value| *value) => return Err("File transfer canceled.".into()),
            result = changes.next() => result
                .ok_or("The Bluetooth service stopped during the transfer.")?
                .map_err(|error| format!("Bluetooth file transfer stopped: {error}"))?,
        };
        if message.header().path().map(|p| p.as_str()) != Some(path.as_str()) {
            continue;
        }
        type PropertyChanges = (String, HashMap<String, OwnedVariant>, Vec<String>);
        if let Ok((interface, delta, invalidated)) = message.body().deserialize::<PropertyChanges>()
            && interface == TRANSFER
        {
            state.extend(delta);
            for name in invalidated {
                state.remove(&name);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_bluetooth_address_notation() {
        assert!(valid_address("11:22:33:44:55:ab"));
        for bad in [
            "",
            "11:22:33:44:55:xx",
            "1122334455ab",
            "11-22-33-44-55-ab",
            "11:22:33:44:55:abc",
        ] {
            assert!(!valid_address(bad));
        }
    }

    #[test]
    fn invalid_request_stops_before_using_the_session_bus() {
        let request = SendRequest {
            local_address: "unavailable".into(),
            remote_address: "11:22:33:44:55:ab".into(),
            path: std::env::temp_dir(),
        };
        assert!(prepare(&request).unwrap_err().contains("address"));
        let request = SendRequest {
            local_address: "aa:bb:cc:dd:ee:ff".into(),
            ..request
        };
        assert!(prepare(&request).unwrap_err().contains("regular file"));
    }
}
