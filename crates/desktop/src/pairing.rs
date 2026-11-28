use crate::identity::{self, Identity};
use crate::log::info;
use litz_core::protocol::{Message, close};
use litz_core::session::{Trust, fingerprint};
use litz_core::transport;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The short ID `litzd devices` prints for a phone.
pub fn phone_id(cert: &[u8]) -> String {
    fingerprint(cert).to_string()[..8].to_owned()
}

struct Owner {
    certificate: Vec<u8>,
    name: String,
    connection: quinn::Connection,
}
#[derive(Default)]
struct Lease {
    generation: u64,
    owner: Option<Owner>,
}
impl Lease {
    fn held_by(&self, connection: &quinn::Connection) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|o| o.connection.stable_id() == connection.stable_id())
    }
    /// Every change of owner starts a new generation, so a phone that read an
    /// older one cannot take over by accident.
    fn hand_to(&mut self, owner: Option<Owner>) -> Option<Owner> {
        self.generation += 1;
        std::mem::replace(&mut self.owner, owner)
    }
}
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

pub struct Hub {
    identity: Arc<Mutex<Identity>>,
    path: PathBuf,
    lease: Mutex<Lease>,
    attempts: Mutex<(Instant, u32)>,
    persistence: Arc<tokio::sync::Semaphore>,
    approval: Arc<tokio::sync::Semaphore>,
    failed: tokio::sync::watch::Sender<bool>,
    connections: Mutex<Vec<(Vec<u8>, quinn::Connection)>>,
}
impl Hub {
    pub fn new(identity: Arc<Mutex<Identity>>, path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            identity,
            path,
            lease: Mutex::new(Lease::default()),
            attempts: Mutex::new((Instant::now(), 0)),
            persistence: Arc::new(tokio::sync::Semaphore::new(1)),
            approval: Arc::new(tokio::sync::Semaphore::new(1)),
            failed: tokio::sync::watch::Sender::new(false),
            connections: Mutex::new(Vec::new()),
        })
    }
    /// One phone may be awaiting an approval prompt; extra requests during that
    /// window are refused, and prompt spam is rate limited.
    pub fn begin_pairing(&self) -> transport::Result<tokio::sync::OwnedSemaphorePermit> {
        let mut attempts = self.attempts.lock().unwrap();
        if attempts.0.elapsed() >= Duration::from_secs(30) {
            *attempts = (Instant::now(), 0);
        }
        if attempts.1 >= 5 {
            return Err("pairing rate limited; try again shortly".into());
        }
        attempts.1 += 1;
        drop(attempts);
        self.approval
            .clone()
            .try_acquire_owned()
            .map_err(|_| "another pairing request is being reviewed".into())
    }
    pub fn failed(&self) -> bool {
        *self.failed.borrow()
    }
    /// Completes once the registry can no longer be saved and litzd must restart.
    pub async fn storage_failed(&self) {
        let _ = self.failed.subscribe().wait_for(|failed| *failed).await;
    }
    pub fn register(&self, connection: &quinn::Connection) -> transport::Result<()> {
        let cert = transport::peer_certificate(connection)?;
        let mut connections = self.connections.lock().unwrap();
        if self.failed() || connections.len() >= 16 {
            return Err("connection registry unavailable".into());
        }
        connections.push((cert, connection.clone()));
        Ok(())
    }
    pub fn unregister(&self, connection: &quinn::Connection) {
        self.connections
            .lock()
            .unwrap()
            .retain(|(_, c)| c.stable_id() != connection.stable_id());
    }
    pub fn trusted(&self, cert: &[u8]) -> bool {
        !self.failed() && self.identity.lock().unwrap().trust.contains(cert)
    }
    pub fn trust(&self) -> Trust {
        self.identity.lock().unwrap().trust.clone()
    }
    /// The phone's name and short ID, for the log.
    pub fn describe(&self, cert: &[u8]) -> String {
        let id = phone_id(cert);
        let identity = self.identity.lock().unwrap();
        match identity.trust.phones.iter().find(|p| p.certificate == cert) {
            Some(phone) => format!("\"{}\" ({id})", phone.name),
            None => format!("an unpaired phone ({id})"),
        }
    }
    pub fn certificate(&self) -> Vec<u8> {
        self.identity.lock().unwrap().certificate.clone()
    }
    /// (certificate, name, last_seen) of the phone a new pairing would replace.
    pub fn replacement(&self) -> Option<(Vec<u8>, String, u64)> {
        let identity = self.identity.lock().unwrap();
        let phone = identity.trust.least_recent()?;
        Some((
            phone.certificate.clone(),
            phone.name.clone(),
            phone.last_seen,
        ))
    }
    pub async fn approve(
        self: &Arc<Self>,
        cert: &[u8],
        name: &str,
        replace: Option<Vec<u8>>,
    ) -> transport::Result<()> {
        let (cert, name) = (cert.to_vec(), name.to_owned());
        let revoked = replace.clone();
        self.persist(
            move |trust| {
                trust
                    .approve(&cert, &name, now(), replace.as_deref())
                    .map_err(|_| "device registry full or invalid")
            },
            revoked,
            identity::save,
        )
        .await
    }
    pub async fn forget(self: &Arc<Self>, cert: &[u8]) -> transport::Result<()> {
        let who = self.describe(cert);
        let cert = cert.to_vec();
        let revoked = Some(cert.clone());
        self.persist(
            move |trust| Ok(trust.forget(&cert)),
            revoked,
            identity::save,
        )
        .await?;
        info!("forgot {who}");
        Ok(())
    }
    pub async fn touch(self: &Arc<Self>, cert: &[u8]) -> transport::Result<()> {
        if self
            .identity
            .lock()
            .unwrap()
            .trust
            .touched(cert, now())
            .is_none()
        {
            return Ok(());
        }
        let cert = cert.to_vec();
        self.persist(
            move |trust| Ok(trust.touched(&cert, now()).unwrap_or_else(|| trust.clone())),
            None,
            identity::save,
        )
        .await
    }
    async fn persist<F, S>(
        self: &Arc<Self>,
        update: F,
        revoke: Option<Vec<u8>>,
        save: S,
    ) -> transport::Result<()>
    where
        F: FnOnce(&Trust) -> Result<Trust, &'static str> + Send + 'static,
        S: FnOnce(&std::path::Path, &Identity) -> Result<(), Box<dyn std::error::Error>>
            + Send
            + 'static,
    {
        let permit = self
            .persistence
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "device registry closed")?;
        let hub = self.clone();
        tokio::task::spawn_blocking(move || -> transport::Result<()> {
            let _permit = permit;
            if hub.failed() {
                return Err("identity storage requires restart".into());
            }
            let mut next = hub.identity.lock().unwrap().clone();
            next.trust = update(&next.trust)?;
            if let Err(error) = save(&hub.path, &next) {
                if error.is::<identity::DurabilityUncertain>() {
                    hub.failed.send_replace(true);
                    hub.identity.lock().unwrap().trust = Trust::default();
                    for (_, connection) in hub.connections.lock().unwrap().iter() {
                        connection.close(close::STORAGE, b"identity storage requires restart");
                    }
                }
                return Err(error.to_string().into());
            }
            *hub.identity.lock().unwrap() = next;
            if let Some(cert) = revoke {
                hub.revoke(&cert);
            }
            Ok(())
        })
        .await?
    }
    fn revoke(&self, cert: &[u8]) {
        for (peer, connection) in self.connections.lock().unwrap().iter() {
            if peer == cert {
                connection.close(close::FORGOTTEN, b"forgotten; pair again");
            }
        }
        let mut lease = self.lease.lock().unwrap();
        if lease.owner.as_ref().is_some_and(|o| o.certificate == cert)
            && let Some(owner) = lease.hand_to(None)
        {
            owner
                .connection
                .close(close::FORGOTTEN, b"forgotten; pair again");
        }
    }
    fn state(lease: &Lease, connection: &quinn::Connection) -> Message {
        let owned = lease.held_by(connection);
        let peer = transport::peer_certificate(connection).ok();
        let stale_self = !owned
            && lease
                .owner
                .as_ref()
                .is_some_and(|o| peer.as_deref() == Some(o.certificate.as_slice()));
        Message::Ownership {
            generation: lease.generation,
            owner: lease
                .owner
                .as_ref()
                .filter(|_| !stale_self)
                .map(|o| o.name.clone()),
            owned,
        }
    }
    pub fn status(&self, connection: &quinn::Connection) -> Message {
        Self::state(&self.lease.lock().unwrap(), connection)
    }
    pub fn acquire(
        &self,
        cert: &[u8],
        connection: &quinn::Connection,
        expected: Option<u64>,
    ) -> transport::Result<Message> {
        // Held until the owner is published, so a concurrent forget either
        // finds this owner to revoke or this check finds the phone gone.
        let identity = self.identity.lock().unwrap();
        if self.failed() || !identity.trust.contains(cert) {
            return Err("forgotten; pair again".into());
        }
        let mut lease = self.lease.lock().unwrap();
        let stale = expected.is_some_and(|generation| generation != lease.generation);
        let another_phone = lease.owner.as_ref().is_some_and(|o| o.certificate != cert);
        if lease.held_by(connection) || stale || (another_phone && expected.is_none()) {
            return Ok(Self::state(&lease, connection));
        }
        let name = identity
            .trust
            .phones
            .iter()
            .find(|p| p.certificate == cert)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Phone".into());
        let who = format!("\"{name}\" ({})", phone_id(cert));
        let previous = lease.hand_to(Some(Owner {
            certificate: cert.to_vec(),
            name,
            connection: connection.clone(),
        }));
        match &previous {
            None => info!("{who} took the audio"),
            Some(old) if old.certificate == cert => {
                info!("{who} moved its audio to a new connection");
            }
            Some(old) => info!("{who} took the audio from \"{}\"", old.name),
        }
        if let Some(previous) = previous {
            previous
                .connection
                .close(close::MOVED, b"audio moved to another phone");
        }
        Ok(Self::state(&lease, connection))
    }
    pub fn release(&self, connection: &quinn::Connection) {
        let mut lease = self.lease.lock().unwrap();
        if lease.held_by(connection)
            && let Some(owner) = lease.hand_to(None)
        {
            info!("\"{}\" released the audio", owner.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn id() -> (Vec<u8>, Vec<u8>) {
        let identity = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
        (
            identity.cert.der().to_vec(),
            identity.signing_key.serialize_der(),
        )
    }

    /// The server's side of a fresh connection from `client`, which is kept
    /// open alongside it.
    async fn accepted(
        server: &quinn::Endpoint,
        client: &quinn::Endpoint,
    ) -> transport::Result<(quinn::Connection, quinn::Connection)> {
        let (connecting, accepting) =
            tokio::join!(client.connect(server.local_addr()?, "litz.local")?, async {
                server.accept().await.unwrap().await
            });
        Ok((accepting?, connecting?))
    }

    /// The (generation, owner, owned) of an ownership reply.
    fn lease(message: Message) -> (u64, Option<String>, bool) {
        let Message::Ownership {
            generation,
            owner,
            owned,
        } = message
        else {
            panic!("expected the ownership, got {message:?}");
        };
        (generation, owner, owned)
    }

    /// A hub saving to its own temporary directory, removed on drop.
    struct Store {
        directory: std::path::PathBuf,
        identity: Arc<Mutex<Identity>>,
        hub: Arc<Hub>,
        cert: Vec<u8>,
        key: Vec<u8>,
    }

    impl Store {
        fn new() -> transport::Result<Self> {
            let (cert, key) = id();
            let mut nonce = [0; 8];
            getrandom::fill(&mut nonce)?;
            let directory =
                std::env::temp_dir().join(format!("litz-lease-{:016x}", u64::from_ne_bytes(nonce)));
            std::fs::create_dir(&directory)?;
            let identity = Arc::new(Mutex::new(Identity {
                registry_version: 1,
                certificate: cert.clone(),
                private_key: key.clone(),
                trust: Trust::default(),
                bind: "127.0.0.1:0".parse()?,
            }));
            let hub = Hub::new(identity.clone(), directory.join("identity.json"));
            Ok(Self {
                directory,
                identity,
                hub,
                cert,
                key,
            })
        }

        fn saved(&self) -> transport::Result<Identity> {
            let bytes = std::fs::read(self.directory.join("identity.json"))?;
            Ok(serde_json::from_slice(&crate::platform::unprotect(
                &bytes,
            )?)?)
        }

        /// A phone endpoint for `phone` that trusts this computer.
        fn client(&self, phone: Vec<u8>, key: Vec<u8>) -> transport::Result<quinn::Endpoint> {
            let mut endpoint = transport::client_endpoint("127.0.0.1:0".parse()?)?;
            endpoint.set_default_client_config(transport::client(self.cert.clone(), phone, key)?);
            Ok(endpoint)
        }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.directory.join("identity.json"));
            let _ = std::fs::remove_dir(&self.directory);
        }
    }

    #[tokio::test]
    async fn two_saved_phones_require_explicit_current_generation_handoff() -> transport::Result<()>
    {
        let store = Store::new()?;
        let hub = &store.hub;
        let (one, one_key) = id();
        let (two, two_key) = id();
        hub.approve(&one, "Phone one", None).await?;
        hub.approve(&two, "Phone two", None).await?;
        hub.approve(&one, "Duplicate", None).await?;
        assert_eq!(store.identity.lock().unwrap().trust.phones.len(), 2);
        let server = transport::server_endpoint(
            transport::server(store.cert.clone(), store.key.clone())?,
            "127.0.0.1:0".parse()?,
        )?;
        let a = store.client(one.clone(), one_key)?;
        let b = store.client(two.clone(), two_key)?;
        let (server_one, _client_one) = accepted(&server, &a).await?;
        hub.register(&server_one)?;
        let (server_two, _client_two) = accepted(&server, &b).await?;
        hub.register(&server_two)?;
        let (generation, _, owned) = lease(hub.acquire(&one, &server_one, None)?);
        assert_eq!((generation, owned), (1, true));
        let (generation, _, owned) = lease(hub.acquire(&two, &server_two, None)?);
        assert_eq!((generation, owned), (1, false));
        assert!(server_one.close_reason().is_none());
        assert!(!lease(hub.acquire(&two, &server_two, Some(0))?).2);
        let (generation, _, owned) = lease(hub.acquire(&two, &server_two, Some(1))?);
        assert_eq!((generation, owned), (2, true));
        hub.release(&server_one); // displaced worker cleanup cannot clear new owner
        let (generation, _, owned) = lease(hub.status(&server_two));
        assert_eq!((generation, owned), (2, true));
        assert!(hub.trusted(&one) && hub.trusted(&two));
        let (replacement_server, _replacement_client) = accepted(&server, &b).await?;
        hub.register(&replacement_server)?;
        let (_, owner, owned) = lease(hub.status(&replacement_server));
        assert!(owner.is_none() && !owned);
        let (generation, _, owned) = lease(hub.acquire(&two, &replacement_server, None)?);
        assert_eq!((generation, owned), (3, true));
        hub.release(&server_two);
        assert!(lease(hub.status(&replacement_server)).2);

        let (idle_server, _idle_client) = accepted(&server, &b).await?;
        hub.register(&idle_server)?;
        hub.forget(&two).await?;
        assert!(idle_server.close_reason().is_some());
        assert!(replacement_server.close_reason().is_some());
        assert!(!hub.trusted(&two));
        assert!(hub.acquire(&two, &server_two, None).is_err());
        assert!(lease(hub.status(&server_one)).1.is_none());
        let saved = store.saved()?;
        assert!(saved.trust.contains(&one) && !saved.trust.contains(&two));
        Ok(())
    }

    #[tokio::test]
    async fn an_approval_that_cannot_be_saved_trusts_nobody() -> transport::Result<()> {
        let store = Store::new()?;
        let unsaved = Hub::new(
            store.identity.clone(),
            store.directory.join("missing/identity.json"),
        );
        let (phone, _) = id();
        assert!(unsaved.approve(&phone, "Phone", None).await.is_err());
        assert!(!unsaved.trusted(&phone));
        Ok(())
    }

    #[tokio::test]
    async fn approvals_wait_for_the_save_in_progress() -> transport::Result<()> {
        let store = Store::new()?;
        let hub = &store.hub;
        let (one, _) = id();
        let (two, _) = id();
        hub.approve(&one, "Phone one", None).await?;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let writer = tokio::spawn({
            let (hub, peer) = (hub.clone(), two.clone());
            async move {
                hub.persist(
                    move |trust| trust.approve(&peer, "Two", 0, None).map_err(|_| "approve"),
                    None,
                    move |path, identity| {
                        let _ = started_tx.send(());
                        resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        identity::save(path, identity)
                    },
                )
                .await
            }
        });
        started_rx.await?;
        assert!(hub.trusted(&one));
        assert!(
            !hub.trusted(&two),
            "a phone is trusted only once it is saved"
        );
        let queued = tokio::spawn({
            let (hub, peer) = (hub.clone(), two.clone());
            async move { hub.approve(&peer, "Queued", None).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!queued.is_finished());
        resume_tx.send(())?;
        writer.await??;
        queued.await??;
        assert!(hub.trusted(&two));
        Ok(())
    }

    #[tokio::test]
    async fn a_save_that_may_be_lost_stops_trusting_every_phone() -> transport::Result<()> {
        let store = Store::new()?;
        let hub = &store.hub;
        let (one, _) = id();
        let (two, _) = id();
        hub.approve(&one, "Phone one", None).await?;
        hub.approve(&two, "Phone two", None).await?;
        let watching = tokio::spawn({
            let hub = hub.clone();
            async move { hub.storage_failed().await }
        });
        let forgotten = hub
            .persist(
                {
                    let two = two.clone();
                    move |trust| Ok(trust.forget(&two))
                },
                None,
                |path, identity| {
                    identity::save(path, identity)?;
                    Err(Box::new(identity::DurabilityUncertain(
                        std::io::Error::other("injected sync failure"),
                    )))
                },
            )
            .await;
        assert!(forgotten.is_err());
        assert!(hub.failed());
        tokio::time::timeout(Duration::from_secs(1), watching).await??;
        assert!(!hub.trusted(&one) && !hub.trusted(&two));
        let (retry, _) = id();
        assert!(hub.approve(&retry, "Retry", None).await.is_err());
        Ok(())
    }
}
