//! The session's MPRIS players. Litz controls the one whose playback changed
//! last, as playerctld does, so pausing a player from the phone keeps it on
//! the phone. Every player is followed through the bus's own signals.
use futures_lite::StreamExt;
use litz_core::protocol::{MediaAction, MediaActions, MediaState, MediaStatus, media_text};
use std::collections::HashMap;
use tokio::sync::{mpsc, watch};
use zbus::names::{BusName, InterfaceName, OwnedUniqueName};
use zbus::wire::OwnedVariant;

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const MAX_PLAYERS: usize = 32;

pub async fn serve_session(
    state: watch::Sender<Option<MediaState>>,
    commands: mpsc::Receiver<super::Command>,
) -> zbus::Result<()> {
    serve(zbus::Connection::session().await?, state, commands).await
}

pub async fn serve(
    connection: zbus::Connection,
    state: watch::Sender<Option<MediaState>>,
    mut commands: mpsc::Receiver<super::Command>,
) -> zbus::Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
    // Subscribed before listing, so no player is missed in between.
    let mut owners = dbus.receive_name_owner_changed().await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .path(PATH)
        .build()?;
    let queue = std::num::NonZeroUsize::new(64).expect("nonzero");
    let mut changes = zbus::MessageStream::for_match_rule(rule, &connection, Some(queue)).await?;
    let mut players = Players::default();
    for name in dbus.list_names().await? {
        if name.starts_with(PREFIX)
            && let Ok(owner) = dbus.get_name_owner(name.as_ref()).await
        {
            players.add(&connection, name.to_string(), owner).await;
        }
    }
    loop {
        let selected = players.selected();
        state.send_if_modified(|current| {
            let changed = *current != selected;
            *current = selected;
            changed
        });
        tokio::select! {
            changed = owners.next() => {
                let changed = changed.ok_or(zbus::Error::Unsupported)?;
                let args = changed.args()?;
                if !args.name().starts_with(PREFIX) {
                    continue;
                }
                let name = args.name().to_string();
                players.remove(&name);
                if let Some(owner) = args.new_owner().as_ref() {
                    players.add(&connection, name, owner.to_owned().into()).await;
                }
            }
            message = changes.next() => {
                let message = message.ok_or(zbus::Error::Unsupported)??;
                players.changed(&connection, &message).await;
            }
            command = commands.recv() => {
                let Some((action, reply)) = command else {
                    return Ok(());
                };
                let _ = reply.send(players.control(&connection, action).await);
            }
        }
    }
}

struct Player {
    name: String,
    owner: OwnedUniqueName,
    identity: Option<String>,
    status: MediaStatus,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    can_control: bool,
    actions: MediaActions,
    /// When its playback last changed, on the players' own clock.
    active: u64,
}

impl Player {
    fn state(&self) -> MediaState {
        let short = self.name.trim_start_matches(PREFIX);
        let short = short.split(".instance").next().unwrap_or(short);
        MediaState {
            player: self
                .identity
                .clone()
                .or_else(|| media_text(short))
                .unwrap_or_else(|| self.name.clone()),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            status: self.status,
            actions: if self.can_control {
                self.actions
            } else {
                MediaActions::default()
            },
        }
    }
}

#[derive(Default)]
struct Players {
    players: Vec<Player>,
    clock: u64,
}

impl Players {
    /// The player whose playback changed last; among those that never
    /// changed while Litz watched, one that plays.
    fn chosen(&self) -> Option<&Player> {
        self.players
            .iter()
            .max_by_key(|player| (player.active, player.status == MediaStatus::Playing))
    }

    fn selected(&self) -> Option<MediaState> {
        self.chosen().map(Player::state)
    }

    fn remove(&mut self, name: &str) {
        self.players.retain(|player| player.name != name);
    }

    /// Players that will not answer are left out; they have no controls to offer.
    async fn add(&mut self, connection: &zbus::Connection, name: String, owner: OwnedUniqueName) {
        if self.players.len() >= MAX_PLAYERS {
            return;
        }
        let Ok(properties) = properties(connection, &owner).await else {
            return;
        };
        let identity = properties
            .get(InterfaceName::from_static_str_unchecked(ROOT), "Identity")
            .await
            .ok()
            .and_then(|identity| String::try_from(identity).ok())
            .and_then(|identity| media_text(&identity));
        let Ok(mut state) = properties
            .get_all(InterfaceName::from_static_str_unchecked(PLAYER))
            .await
        else {
            return;
        };
        let status = state
            .remove("PlaybackStatus")
            .and_then(status)
            .unwrap_or(MediaStatus::Stopped);
        let mut player = Player {
            name,
            owner,
            identity,
            status,
            title: None,
            artist: None,
            album: None,
            can_control: false,
            actions: MediaActions::default(),
            active: 0,
        };
        if status == MediaStatus::Playing {
            self.clock += 1;
            player.active = self.clock;
        }
        player.update(state, &mut self.clock);
        self.players.push(player);
    }

    async fn changed(&mut self, connection: &zbus::Connection, message: &zbus::Message) {
        let header = message.header();
        let Some(sender) = header.sender() else {
            return;
        };
        let Ok((interface, changed, invalidated)) =
            message
                .body()
                .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
        else {
            return;
        };
        let Some(player) = self
            .players
            .iter_mut()
            .find(|player| player.owner == *sender)
        else {
            return;
        };
        if interface != PLAYER {
            return;
        }
        player.update(changed, &mut self.clock);
        if !invalidated.is_empty()
            && let Ok(properties) = properties(connection, &player.owner).await
            && let Ok(state) = properties
                .get_all(InterfaceName::from_static_str_unchecked(PLAYER))
                .await
        {
            player.update(state, &mut self.clock);
        }
    }

    async fn control(&self, connection: &zbus::Connection, action: MediaAction) -> bool {
        let Some(player) = self.chosen() else {
            return false;
        };
        let method = match action {
            MediaAction::Play => "Play",
            MediaAction::Pause => "Pause",
            MediaAction::Next => "Next",
            MediaAction::Previous => "Previous",
        };
        let Ok(proxy) = zbus::Proxy::new(connection, player.owner.clone(), PATH, PLAYER).await
        else {
            return false;
        };
        proxy.call_method(method, &()).await.is_ok()
    }
}

impl Player {
    /// Applies the Player properties in `changed`, which may be all of them
    /// or only those that changed. `clock` dates a change of playback.
    fn update(&mut self, mut changed: HashMap<String, OwnedVariant>, clock: &mut u64) {
        if let Some(status) = changed.remove("PlaybackStatus").and_then(status)
            && status != self.status
        {
            *clock += 1;
            self.active = *clock;
            self.status = status;
        }
        if let Some(mut metadata) = changed
            .remove("Metadata")
            .and_then(|value| HashMap::<String, OwnedVariant>::try_from(value).ok())
        {
            let mut text = |key: &str| {
                let value = String::try_from(metadata.remove(key)?).ok()?;
                media_text(&value)
            };
            self.title = text("xesam:title");
            self.album = text("xesam:album");
            self.artist = metadata
                .remove("xesam:artist")
                .and_then(|artists| Vec::<String>::try_from(artists).ok())
                .and_then(|artists| media_text(&artists.join(", ")));
        }
        let mut flag = |key: &str, current: bool| {
            changed
                .remove(key)
                .and_then(|value| bool::try_from(value).ok())
                .unwrap_or(current)
        };
        self.can_control = flag("CanControl", self.can_control);
        self.actions = MediaActions {
            play: flag("CanPlay", self.actions.play),
            pause: flag("CanPause", self.actions.pause),
            next: flag("CanGoNext", self.actions.next),
            previous: flag("CanGoPrevious", self.actions.previous),
        };
    }
}

fn status(value: OwnedVariant) -> Option<MediaStatus> {
    Some(match String::try_from(value).ok()?.as_str() {
        "Playing" => MediaStatus::Playing,
        "Paused" => MediaStatus::Paused,
        _ => MediaStatus::Stopped,
    })
}

async fn properties<'a>(
    connection: &zbus::Connection,
    owner: &'a OwnedUniqueName,
) -> zbus::Result<zbus::fdo::PropertiesProxy<'a>> {
    zbus::fdo::PropertiesProxy::builder(connection)
        .destination(BusName::from(owner.as_ref()))
        .path(PATH)
        .build()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;
    use zbus::object_server::SignalEmitter;
    use zbus::wire::Variant;

    /// A private session bus, so the test never sees the person's players.
    struct Bus {
        daemon: Child,
        address: String,
    }

    impl Bus {
        fn start() -> Self {
            use std::io::BufRead;
            let mut daemon = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon");
            let mut address = String::new();
            std::io::BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            Self {
                daemon,
                address: address.trim().to_owned(),
            }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.address.as_str())
                .build()
                .await
                .unwrap()
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    struct Root(&'static str);

    #[zbus::interface(name = "org.mpris.MediaPlayer2")]
    impl Root {
        #[zbus(property)]
        fn identity(&self) -> String {
            self.0.into()
        }
    }

    struct Fake {
        playing: bool,
        title: &'static str,
    }

    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl Fake {
        async fn play(&mut self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
            self.playing = true;
            let _ = self.playback_status_changed(&emitter).await;
        }

        async fn pause(&mut self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
            self.playing = false;
            let _ = self.playback_status_changed(&emitter).await;
        }

        #[zbus(property)]
        fn playback_status(&self) -> String {
            if self.playing { "Playing" } else { "Paused" }.into()
        }

        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, OwnedVariant> {
            let artists = Variant::from(vec!["One", "Two"]);
            HashMap::from([
                (
                    "xesam:title".into(),
                    Variant::from(self.title).try_into().unwrap(),
                ),
                ("xesam:artist".into(), artists.try_into().unwrap()),
            ])
        }

        #[zbus(property)]
        fn can_control(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_play(&self) -> bool {
            !self.playing
        }

        #[zbus(property)]
        fn can_pause(&self) -> bool {
            self.playing
        }

        #[zbus(property)]
        fn can_go_next(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn can_go_previous(&self) -> bool {
            false
        }
    }

    async fn player(
        bus: &Bus,
        name: &str,
        identity: &'static str,
        title: &'static str,
    ) -> zbus::Connection {
        let connection = bus.connect().await;
        connection
            .object_server()
            .at(PATH, Root(identity))
            .await
            .unwrap();
        let fake = Fake {
            playing: false,
            title,
        };
        connection.object_server().at(PATH, fake).await.unwrap();
        connection
            .request_name(format!("{PREFIX}{name}"))
            .await
            .unwrap();
        connection
    }

    async fn until(
        seen: &mut watch::Receiver<Option<MediaState>>,
        done: impl Fn(&MediaState) -> bool,
    ) -> MediaState {
        let found = {
            let wait = seen.wait_for(|state| state.as_ref().is_some_and(&done));
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .map(|state| state.unwrap().clone())
        };
        match found {
            Ok(state) => state.unwrap(),
            Err(_) => panic!("the player stayed {:?}", *seen.borrow()),
        }
    }

    #[tokio::test]
    #[ignore = "requires dbus-daemon; run in nix develop"]
    async fn litz_follows_and_controls_the_player_that_last_started_playing() {
        let bus = Bus::start();
        let _first = player(&bus, "first", "First", "Song").await;
        let (state, mut seen) = watch::channel(None);
        let (commands, requests) = mpsc::channel(4);
        tokio::spawn(serve(bus.connect().await, state, requests));
        let control = |action| {
            let commands = commands.clone();
            async move {
                let (reply, accepted) = tokio::sync::oneshot::channel();
                commands.send((action, reply)).await.unwrap();
                accepted.await.unwrap()
            }
        };

        let paused = until(&mut seen, |state| state.player == "First").await;
        assert_eq!(paused.title.as_deref(), Some("Song"));
        assert_eq!(paused.artist.as_deref(), Some("One, Two"));
        assert_eq!(paused.status, MediaStatus::Paused);
        assert!(paused.actions.play && !paused.actions.pause && !paused.actions.next);
        assert!(control(MediaAction::Play).await);
        until(&mut seen, |state| state.status == MediaStatus::Playing).await;

        let second = player(&bus, "second.instance42", "Second", "Other").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            seen.borrow().as_ref().unwrap().player,
            "First",
            "a paused player waits"
        );
        zbus::Proxy::new(&second, format!("{PREFIX}second.instance42"), PATH, PLAYER)
            .await
            .unwrap()
            .call_method("Play", &())
            .await
            .unwrap();
        until(&mut seen, |state| state.player == "Second").await;
        assert!(control(MediaAction::Pause).await);
        let second_paused = until(&mut seen, |state| state.status == MediaStatus::Paused).await;
        assert_eq!(second_paused.player, "Second", "pausing it keeps it chosen");

        drop(second);
        until(&mut seen, |state| state.player == "First").await;
    }
}
