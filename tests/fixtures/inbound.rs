use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bluet::obex::inbound::{ReceiveRequest, ReceiveUpdate, start_receive};
use tokio::sync::mpsc;
use zbus::message::Header;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Proxy, Variant, interface};

use super::{LOCAL, REMOTE};

const SESSION: &str = "/org/bluez/obex/server/session1";
const TRANSFER: &str = "/org/bluez/obex/server/session1/transfer1";
const WRONG_SESSION: &str = "/org/bluez/obex/server/session2";
const WRONG_TRANSFER: &str = "/org/bluez/obex/server/session2/transfer2";
const FILE: &str = "test-note.txt";

type Registered = Arc<Mutex<Option<(String, String)>>>;
struct Manager(Registered);

#[interface(name = "org.bluez.obex.AgentManager1")]
impl Manager {
    fn register_agent(&self, path: OwnedObjectPath, #[zbus(header)] header: Header<'_>) {
        let owner = header.sender().expect("an agent connection has a sender");
        assert!(
            self.0
                .lock()
                .unwrap()
                .replace((owner.to_string(), path.to_string()))
                .is_none()
        );
    }

    fn unregister_agent(&self, path: OwnedObjectPath) {
        assert_eq!(self.0.lock().unwrap().take().unwrap().1, path.as_str());
    }
}

struct Session {
    root: String,
    peer: &'static str,
}

#[interface(name = "org.bluez.obex.Session1")]
impl Session {
    #[zbus(property)]
    fn source(&self) -> &str {
        LOCAL
    }

    #[zbus(property)]
    fn destination(&self) -> &str {
        self.peer
    }

    #[zbus(property)]
    fn root(&self) -> &str {
        &self.root
    }
}

struct Transfer(&'static str);

#[interface(name = "org.bluez.obex.Transfer1")]
impl Transfer {
    #[zbus(property)]
    fn name(&self) -> &str {
        FILE
    }

    #[zbus(property)]
    fn size(&self) -> u64 {
        4
    }

    #[zbus(property)]
    fn session(&self) -> OwnedObjectPath {
        self.0.try_into().unwrap()
    }

    fn cancel(&self) {}
}

async fn update(
    events: &mut mpsc::UnboundedReceiver<ReceiveUpdate>,
    context: &str,
) -> ReceiveUpdate {
    tokio::time::timeout(Duration::from_secs(8), events.recv())
        .await
        .unwrap_or_else(|_| panic!("waiting for {context}"))
        .unwrap_or_else(|| panic!("receive stream stopped before {context}"))
}

async fn offer(bus: Connection, registered: (String, String), path: &str) -> zbus::Result<String> {
    let proxy = Proxy::new(
        &bus,
        registered.0.as_str(),
        registered.1.as_str(),
        "org.bluez.obex.Agent1",
    )
    .await?;
    let transfer: OwnedObjectPath = path.try_into().unwrap();
    proxy.call("AuthorizePush", &(transfer,)).await
}

pub(super) async fn verify_receive(bus: &Connection) {
    let root = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let registered = Registered::default();
    bus.object_server()
        .at("/org/bluez/obex", Manager(registered.clone()))
        .await
        .unwrap();
    for (session, transfer, peer) in [
        (SESSION, TRANSFER, REMOTE),
        (WRONG_SESSION, WRONG_TRANSFER, "22:33:44:55:66:77"),
    ] {
        bus.object_server()
            .at(
                session,
                Session {
                    root: root.path().to_str().unwrap().into(),
                    peer,
                },
            )
            .await
            .unwrap();
        bus.object_server()
            .at(transfer, Transfer(session))
            .await
            .unwrap();
    }
    let request = || ReceiveRequest {
        local_address: LOCAL.into(),
        peer_address: REMOTE.into(),
        destination: destination.path().to_owned(),
    };

    let (transfer, mut events) = start_receive(request()).unwrap();
    assert!(matches!(
        update(&mut events, "listening").await,
        ReceiveUpdate::Listening
    ));
    let registration = registered.lock().unwrap().clone().unwrap();
    let unrelated = offer(bus.clone(), registration.clone(), WRONG_TRANSFER)
        .await
        .unwrap_err();
    assert!(
        unrelated
            .to_string()
            .contains("org.bluez.obex.Error.Rejected")
    );
    let offer_task = tokio::spawn(offer(bus.clone(), registration, TRANSFER));
    assert!(
        matches!(update(&mut events, "file offer").await, ReceiveUpdate::Offer { name, size: 4 } if name == FILE)
    );
    assert!(
        !offer_task.is_finished(),
        "BlueZ must still be awaiting explicit approval"
    );
    assert!(
        root.path().read_dir().unwrap().next().is_none(),
        "do not stage before approval"
    );
    transfer.cancel_and_wait().await;
    let refused = offer_task.await.unwrap().unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("org.bluez.obex.Error.Rejected")
    );
    assert!(matches!(
        update(&mut events, "decline result").await,
        ReceiveUpdate::Finished(Err(_))
    ));
    assert!(registered.lock().unwrap().is_none());

    for existing in [false, true] {
        let (mut transfer, mut events) = start_receive(request()).unwrap();
        assert!(matches!(
            update(&mut events, "listen again").await,
            ReceiveUpdate::Listening
        ));
        let registration = registered.lock().unwrap().clone().unwrap();
        let offer_task = tokio::spawn(offer(bus.clone(), registration, TRANSFER));
        assert!(
            matches!(update(&mut events, "file offer").await, ReceiveUpdate::Offer { name, size: 4 } if name == FILE)
        );
        assert!(transfer.approve());
        assert!(!transfer.approve(), "approval is single-use");
        let staged = PathBuf::from(offer_task.await.unwrap().unwrap());
        assert!(staged.starts_with(root.path()));
        assert!(!staged.starts_with(destination.path()));
        assert!(!destination.path().join(FILE).exists());
        // The private synthetic daemon writes only our generated sample.
        std::fs::write(&staged, b"note").unwrap();
        if existing {
            // A local user creates another ordinary file while the transfer
            // is in flight. Publishing must never replace it.
            std::fs::write(destination.path().join(FILE), b"other").unwrap();
        }
        let properties = HashMap::from([(
            "Status",
            OwnedVariant::try_from(Variant::from("complete")).unwrap(),
        )]);
        bus.emit_signal(
            None::<&str>,
            TRANSFER,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &("org.bluez.obex.Transfer1", properties, Vec::<String>::new()),
        )
        .await
        .unwrap();
        assert!(matches!(
            update(&mut events, "confirmed transfer").await,
            ReceiveUpdate::Receiving
        ));
        let ReceiveUpdate::Finished(result) = update(&mut events, "finished transfer").await else {
            panic!("missing completion");
        };
        if existing {
            assert!(result.unwrap_err().contains("without replacing"));
            assert_eq!(
                std::fs::read(destination.path().join(FILE)).unwrap(),
                b"other"
            );
        } else {
            assert_eq!(result.unwrap(), Path::new(destination.path()).join(FILE));
            assert_eq!(
                std::fs::read(destination.path().join(FILE)).unwrap(),
                b"note"
            );
            std::fs::remove_file(destination.path().join(FILE)).unwrap();
        }
        assert!(
            !staged.exists(),
            "the transaction must dispose of private staging"
        );
        assert!(registered.lock().unwrap().is_none());
    }
}
