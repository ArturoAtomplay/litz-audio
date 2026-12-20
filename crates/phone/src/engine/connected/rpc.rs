use super::super::media::Media;
use super::super::shared::Shared;
use super::Connected;
use crate::Identity;
use crate::failure::Failure;
use litz_core::protocol::{Code, Message, Record, close};
use litz_core::transport::{self, Control, Result};
use std::time::Duration;

impl Connected {
    /// waits on a reply; the supervisor acts on pushes after it.
    pub(crate) async fn event(&mut self) -> Result<()> {
        let capture_deadline =
            tokio::time::Instant::from_std(self.media.last_capture_at + Duration::from_secs(3));
        let watching_capture = self.media.encoder.is_some() && self.media.audio.is_some();
        tokio::select! {
            result = self.media.event() => result,
            () = tokio::time::sleep_until(capture_deadline), if watching_capture => {
                Err(Failure::AudioDiscontinuity.into())
            }
            record = self.control.read() => match record? {
                Record { request_id: 0, message, .. } => self.pushed(message),
                _ if self.unanswered > 0 => {
                    self.unanswered -= 1;
                    Ok(())
                }
                _ => Err(Failure::UnexpectedReply.into()),
            }
        }
    }

    fn pushed(&mut self, message: Message) -> Result<()> {
        match message {
            Message::Capabilities {
                desktop: Some(desktop),
                ..
            } => {
                self.revision = desktop.revision;
                self.desktop = Some(desktop);
            }
            Message::Error {
                code: Code::RouteConflict,
            } => self.capture_lost = true,
            Message::Media { media } => self.player = media,
            _ => return Err(Failure::UnexpectedReply.into()),
        }
        Ok(())
    }

    pub(crate) async fn rpc(&mut self, message: Message) -> Result<Message> {
        self.rpc_within(message, Duration::from_secs(5)).await
    }
    pub(crate) async fn rpc_within(
        &mut self,
        message: Message,
        limit: Duration,
    ) -> Result<Message> {
        self.request = self.request.wrapping_add(1).max(1);
        self.control
            .write(&Record::new(self.request, message))
            .await?;
        let deadline = tokio::time::sleep(limit);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => {
                    self.unanswered += 1;
                    return Err(Failure::ControlTimeout.into());
                }
                record = self.control.read() => {
                    let record = record?;
                    if record.request_id == 0 {
                        self.pushed(record.message)?;
                        continue;
                    }
                    if record.request_id != self.request && self.unanswered > 0 {
                        self.unanswered -= 1;
                        continue;
                    }
                    if record.request_id != self.request {
                        return Err(Failure::UnexpectedReply.into());
                    }
                    if let Message::Status { revision, running } = &record.message {
                        self.revision = *revision;
                        self.running = *running;
                    }
                    if let Message::Ownership { generation, owner, owned } = &record.message {
                        self.generation = *generation;
                        self.owner.clone_from(owner);
                        self.owned = *owned;
                    }
                    return Ok(record.message);
                }
                result = self.media.event() => { result?; }
            }
        }
    }
}

pub(crate) fn refusal(response: &Message) -> Option<Failure> {
    match response {
        Message::Status { .. } => None,
        Message::Error { code } => Some(Failure::ComputerRefused { reason: *code }),
        _ => Some(Failure::UnexpectedReply),
    }
}

pub(crate) async fn connect(identity: &Identity, shared: &Shared) -> Result<Box<Connected>> {
    let bind = if identity.endpoint.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let mut endpoint = transport::client_endpoint(bind.parse()?)?;
    endpoint.set_default_client_config(transport::client(
        identity.desktop.clone(),
        identity.certificate.clone(),
        identity.private_key.clone(),
    )?);
    let connection = tokio::time::timeout(
        Duration::from_secs(5),
        endpoint.connect(identity.endpoint, "litz.local")?,
    )
    .await
    .map_err(|_| Failure::ConnectTimeout)?
    .map_err(|error| -> transport::Error {
        if matches!(&error, quinn::ConnectionError::TransportError(e) if u64::from(e.code) == close::NO_COMMON_PROTOCOL)
        {
            Failure::ProtocolMismatch.into()
        } else {
            error.into()
        }
    })?;
    // Root verification alone would permit another CA-signed leaf. The pairing
    // approval pins the exact certificate as well.
    if transport::peer_certificate(&connection)? != identity.desktop {
        return Err(Failure::IdentityChanged.into());
    }
    let control = Control::new(connection.open_bi().await?);
    let mut c = Box::new(Connected {
        _endpoint: endpoint,
        control,
        request: 0,
        unanswered: 0,
        epoch: 0,
        revision: 0,
        running: [None, None],
        direction_errors: [None, None],
        desktop: None,
        owner: None,
        generation: 0,
        owned: false,
        capture_lost: false,
        player: None,
        media: Box::new(Media::new(connection, shared.clone())),
    });
    match c.rpc(Message::GetState {}).await? {
        Message::Status { .. } => {}
        Message::Error {
            code: Code::Unauthorized,
        } => return Err(Failure::Revoked.into()),
        Message::Error { code } => return Err(Failure::ComputerRefused { reason: code }.into()),
        _ => return Err(Failure::UnexpectedReply.into()),
    }
    c.rpc(Message::GetOwnership {}).await?;
    c.refresh_routes().await?;
    Ok(c)
}
