use litz_core::{
    media::{
        codec::Encoder,
        receiver::{CHUNK, Receiver},
    },
    protocol::*,
    session::{Session, Trust},
    transport::{self, Control, Result},
};
use std::{
    num::NonZeroU32,
    sync::{Arc, RwLock},
    time::Duration,
};

fn identity() -> (Vec<u8>, Vec<u8>) {
    let id = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
    (id.cert.der().to_vec(), id.signing_key.serialize_der())
}

#[tokio::test(flavor = "current_thread")]
async fn callback_burst_yields_to_transport_without_dropping_frames() -> Result<()> {
    let (cert, key) = identity();
    let (phone, phone_key) = identity();
    let server = transport::server_endpoint(
        transport::server(cert.clone(), key)?,
        "127.0.0.1:0".parse()?,
    )?;
    let mut client = transport::client_endpoint("127.0.0.1:0".parse()?)?;
    client.set_default_client_config(transport::client(cert, phone, phone_key)?);
    let (incoming, outgoing) = tokio::join!(
        async { server.accept().await.unwrap().await },
        client.connect(server.local_addr()?, "litz.local")?,
    );
    let incoming = incoming?;
    let outgoing = outgoing?;
    let receive = tokio::spawn(async move {
        let mut packets = Vec::with_capacity(5);
        for _ in 0..5 {
            packets.push(incoming.read_datagram().await?);
        }
        Ok::<_, quinn::ConnectionError>(packets)
    });
    let mut sender = transport::MediaSender::default();
    for sequence in 0..5u8 {
        if sequence == 2 {
            let packet = [sequence; 256];
            tokio::select! {
                biased;
                result = sender.send(&outgoing, &packet) => {
                    panic!("third burst frame should yield before submission: {result:?}");
                }
                _ = std::future::ready(()) => {}
            }
        }
        assert!(
            sender.send(&outgoing, &[sequence; 256]).await?,
            "dropped burst frame {sequence}"
        );
    }
    let packets = tokio::time::timeout(Duration::from_secs(2), receive).await???;
    assert_eq!(packets.len(), 5);
    for (sequence, packet) in packets.iter().enumerate() {
        assert_eq!(packet.as_ref(), &[sequence as u8; 256]);
    }
    Ok(())
}
async fn connect(
    endpoint: &quinn::Endpoint,
    addr: std::net::SocketAddr,
) -> Result<(quinn::Connection, Control)> {
    let c = endpoint.connect(addr, "litz.local")?.await?;
    let control = Control::new(c.open_bi().await?);
    Ok((c, control))
}
async fn rpc(control: &mut Control, id: u32, message: Message) -> Result<Message> {
    control.write(&Record::new(id, message)).await?;
    Ok(control.read().await?.message)
}

async fn open_session(control: &mut Control) -> Result<Message> {
    rpc(control, 1, Message::GetState {}).await
}

#[tokio::test(flavor = "current_thread")]
async fn secure_duplex_pairing_pinning_and_busy() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), exercise()).await?
}
const MIC: Config = Config {
    stream: Stream::Mic,
    epoch: NonZeroU32::MIN,
};
const PLAYBACK: Config = Config {
    stream: Stream::Playback,
    epoch: NonZeroU32::MIN,
};

/// Ends a connection with `code`, after the phone has read it.
async fn refuse(control: &mut Control, code: Code) -> Result<()> {
    control
        .write(&Record::new(1, Message::Error { code }))
        .await?;
    control.send.finish()?;
    let _ = control.send.stopped().await;
    Ok(())
}

/// Serves one phone at a time: strangers are unauthorized and a second
/// trusted phone is busy.
fn listen(
    server: quinn::Endpoint,
    trust: Arc<RwLock<Trust>>,
    session: Arc<tokio::sync::Mutex<Session>>,
) -> tokio::task::JoinHandle<()> {
    let occupied = Arc::new(tokio::sync::Mutex::new(false));
    tokio::spawn(async move {
        let mut workers = tokio::task::JoinSet::new();
        while let Some(incoming) = server.accept().await {
            if workers.len() >= 4 {
                incoming.refuse();
                continue;
            }
            let (session, trust, occupied) = (session.clone(), trust.clone(), occupied.clone());
            workers.spawn(async move {
                let Ok(Ok(c)) = tokio::time::timeout(Duration::from_secs(3), incoming).await else {
                    return;
                };
                let result = async {
                    let mut control = Control::new(c.accept_bi().await?);
                    let request = control.read().await?;
                    assert!(matches!(request.message, Message::GetState {}));
                    let cert = transport::peer_certificate(&c)?;
                    if !trust.read().unwrap().contains(&cert) {
                        return refuse(&mut control, Code::Unauthorized).await;
                    }
                    if std::mem::replace(&mut *occupied.lock().await, true) {
                        return refuse(&mut control, Code::Busy).await;
                    }
                    let result = serve(&c, &mut control, &session).await;
                    *occupied.lock().await = false;
                    *session.lock().await = Session::new(0);
                    result
                }
                .await;
                if result.is_err() {
                    c.close(1u8.into(), b"fixture error");
                }
            });
            while workers.try_join_next().is_some() {}
        }
        workers.shutdown().await;
    })
}

fn phone_client(desktop: &[u8], phone: Vec<u8>, key: Vec<u8>) -> Result<quinn::Endpoint> {
    let mut endpoint = transport::client_endpoint("127.0.0.1:0".parse()?)?;
    endpoint.set_default_client_config(transport::client(desktop.to_vec(), phone, key)?);
    Ok(endpoint)
}

/// Sends the phone's microphone for 2.2 s while it listens to the computer.
/// Returns the packets it received and the energy it rendered from them.
async fn duplex(c: &quinn::Connection) -> Result<(u32, f64)> {
    let mut encoder = Encoder::try_new(MIC)?;
    let mut sender = transport::MediaSender::default();
    let mut receiver = Receiver::try_new(PLAYBACK)?;
    let mut packet = [0; MAX_DATAGRAM];
    let mut chunk = [0.0; CHUNK * 2];
    let signal: [f32; FRAME] = std::array::from_fn(|i| (i as f32 * 0.13).sin() * 0.1);
    let start = tokio::time::Instant::now();
    let mut clock = tokio::time::interval(Duration::from_millis(10));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (mut received, mut energy) = (0, 0.0);
    for _ in 0..220 {
        loop {
            tokio::select! {
                _ = clock.tick() => break,
                packet = c.read_datagram() => {
                    receiver.push(&packet?, start.elapsed().as_secs_f64())?;
                    received += 1;
                }
            }
        }
        let size = encoder.encode(&signal, &mut packet, c.max_datagram_size().unwrap_or(0))?;
        sender.send(c, &packet[..size]).await?;
        for _ in 0..FRAME / CHUNK {
            receiver.render(start.elapsed().as_secs_f64(), &mut chunk)?;
            energy += chunk.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
        }
    }
    Ok((received, energy))
}

async fn exercise() -> Result<()> {
    let (cert, key) = identity();
    let (phone, phone_key) = identity();
    let trust = Arc::new(RwLock::new(
        Trust::default().approve(&phone, "Phone", 0, None).unwrap(),
    ));
    let server = transport::server_endpoint(
        transport::server(cert.clone(), key)?,
        "127.0.0.1:0".parse()?,
    )?;
    let addr = server.local_addr()?;
    let session = Arc::new(tokio::sync::Mutex::new(Session::new(0)));
    let accept = listen(server.clone(), trust.clone(), session);
    let client = phone_client(&cert, phone.clone(), phone_key)?;
    let (c, mut control) = connect(&client, addr).await?;
    assert!(matches!(
        open_session(&mut control).await?,
        Message::Status { .. }
    ));
    assert!(trust.read().unwrap().contains(&phone));
    let (stranger, stranger_key) = identity();
    let stranger_client = phone_client(&cert, stranger, stranger_key)?;
    let (_stranger_connection, mut stranger_control) = connect(&stranger_client, addr).await?;
    assert!(matches!(
        open_session(&mut stranger_control).await?,
        Message::Error {
            code: Code::Unauthorized
        }
    ));
    let routes = rpc(&mut control, 3, Message::Capabilities { desktop: None }).await?;
    assert!(matches!(routes, Message::Capabilities { desktop: None }));
    let (second, mut second_control) = connect(&client, addr).await?;
    assert!(matches!(
        open_session(&mut second_control).await?,
        Message::Error { code: Code::Busy }
    ));
    second.close(0u8.into(), b"done");
    for config in [MIC, PLAYBACK] {
        let started = rpc(&mut control, 4, Message::Start(config)).await?;
        assert!(
            matches!(started, Message::Status { running, .. } if running[config.index()] == Some(config))
        );
    }
    let (received, energy) = duplex(&c).await?;
    assert!(
        received > 180 && energy > 10.0,
        "{received} packets, energy {energy}"
    );
    let stop = Message::Stop {
        stream: Stream::Mic,
    };
    assert!(matches!(
        rpc(&mut control, 5, stop).await?,
        Message::Status { .. }
    ));
    c.close(0u8.into(), b"done");
    server.close(0u8.into(), b"done");
    accept.abort();
    Ok(())
}

async fn serve(
    c: &quinn::Connection,
    control: &mut Control,
    session: &tokio::sync::Mutex<Session>,
) -> Result<()> {
    control
        .write(&Record::new(
            1,
            Message::Status {
                revision: 0,
                running: [None; 2],
            },
        ))
        .await?;
    let mut receiver = Receiver::try_new(MIC)?;
    let mut encoder = Encoder::try_new(PLAYBACK)?;
    let mut sender = transport::MediaSender::default();
    let signal: [f32; FRAME * 2] = std::array::from_fn(|i| (i as f32 * 0.07).sin() * 0.1);
    let mut packet = [0; MAX_DATAGRAM];
    let mut out = [0.0; CHUNK];
    let mut energy = 0.0;
    let start = tokio::time::Instant::now();
    let mut clock = tokio::time::interval(Duration::from_millis(10));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            request = control.read() => {
                let request = request?;
                let mut owner = session.lock().await;
                let message = match request.message {
                    Message::Capabilities { .. } => Message::Capabilities { desktop: None },
                    Message::Start(config) => { owner.start(config).map_err(|_| "start")?; Message::Status { revision:0,running:owner.running } }
                    Message::Stop { stream } => {
                        assert!(energy > 10.0); owner.stop(stream);
                        receiver.clear(); Message::Status { revision:0,running:owner.running }
                    }
                    _ => Message::Error { code:Code::Unsupported },
                };
                drop(owner); control.write(&Record::new(request.request_id,message)).await?;
            }
            packet = c.read_datagram() => {
                let packet = packet?;
                if session.lock().await.running[0].is_some() { receiver.push(&packet,start.elapsed().as_secs_f64())?; }
            }
            _ = clock.tick() => {
                let owner = session.lock().await;
                if owner.running[0].is_some() {
                    for _ in 0..FRAME / CHUNK {
                        receiver.render(start.elapsed().as_secs_f64(), &mut out)?;
                        energy += out.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
                    }
                }
                if owner.running[1].is_some() {
                    let size = encoder.encode(&signal,&mut packet,c.max_datagram_size().unwrap_or(0))?;
                    sender.send(c,&packet[..size]).await?;
                }
            }
        }
    }
}
