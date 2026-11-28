use crate::log::warning;
use litz_core::protocol::APPROVAL_WINDOW;
use std::future::Future;
use std::net::IpAddr;

pub struct Request<'a> {
    pub name: &'a str,
    pub address: IpAddr,
    pub code: &'a str,
    /// Name and last-seen time of the phone that allowing this forgets.
    pub replaces: Option<(&'a str, u64)>,
}

impl Request<'_> {
    fn question(&self) -> String {
        format!("Allow “{}” ({}) to connect?", self.name, self.address)
    }

    fn details(&self) -> String {
        let mut text = format!("Check that the phone shows {}.", self.code);
        if let Some((name, last_seen)) = self.replaces {
            let days = now().saturating_sub(last_seen) / 86_400;
            text += &format!(
                "\n\nAll {} pairing slots are in use. Allowing forgets “{name}”, last used {days} days ago.",
                litz_core::session::MAX_PHONES
            );
        }
        text
    }
}

#[cfg(any(target_os = "linux", windows))]
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// How a pairing prompt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Allowed,
    Declined,
    Unanswered,
}

/// `None` when no prompt can be shown. The prompt is withdrawn, unanswered,
/// once `abandoned` completes or the approval window ends.
#[cfg(target_os = "linux")]
pub async fn approve(request: &Request<'_>, abandoned: impl Future<Output = ()>) -> Option<Answer> {
    let mut abandoned = std::pin::pin!(abandoned);
    match notification::ask(request, abandoned.as_mut()).await {
        Ok(answer) => Some(answer),
        Err(error) => {
            warning!("no desktop notification ({error}); asking on the terminal");
            terminal::ask(request, abandoned).await
        }
    }
}

#[cfg(target_os = "linux")]
mod terminal {
    use super::{APPROVAL_WINDOW, Answer, Future, Request};
    use std::io::BufRead;
    use std::pin::Pin;
    use std::sync::OnceLock;
    use tokio::sync::{Mutex, mpsc};

    /// One thread owns stdin for the life of the process: a reader per prompt
    /// would outlive an expired prompt and swallow the next answer.
    fn lines() -> &'static Mutex<mpsc::Receiver<String>> {
        static LINES: OnceLock<Mutex<mpsc::Receiver<String>>> = OnceLock::new();
        LINES.get_or_init(|| {
            let (sender, receiver) = mpsc::channel(1);
            let _ = std::thread::Builder::new()
                .name("litz-stdin".into())
                .spawn(move || {
                    for line in std::io::stdin().lock().lines() {
                        let Ok(line) = line else { break };
                        if sender.blocking_send(line).is_err() {
                            break;
                        }
                    }
                });
            Mutex::new(receiver)
        })
    }

    pub async fn ask(
        request: &Request<'_>,
        abandoned: Pin<&mut impl Future<Output = ()>>,
    ) -> Option<Answer> {
        let mut lines = lines().lock().await;
        while lines.try_recv().is_ok() {}
        eprint!("{}\n{}\n[y/N] ", request.question(), request.details());
        tokio::select! {
            line = lines.recv() => line.map(|line| {
                if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    Answer::Allowed
                } else {
                    Answer::Declined
                }
            }),
            _ = tokio::time::sleep(APPROVAL_WINDOW) => Some(Answer::Unanswered),
            _ = abandoned => Some(Answer::Unanswered),
        }
    }
}

#[cfg(target_os = "linux")]
mod notification {
    use super::{APPROVAL_WINDOW, Answer, Future, Request, escape};
    use futures_lite::StreamExt;
    use std::collections::HashMap;
    use std::pin::Pin;
    use zbus::Variant;

    /// The NotificationClosed reason for a notification the user dismissed.
    const DISMISSED_BY_USER: u32 = 2;

    /// `Err` only when no server can show buttons; dismissing the
    /// notification is a refusal.
    pub async fn ask(
        request: &Request<'_>,
        abandoned: Pin<&mut impl Future<Output = ()>>,
    ) -> zbus::Result<Answer> {
        let connection = zbus::Connection::session().await?;
        let proxy = zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await?;
        let capabilities: Vec<String> = proxy.call("GetCapabilities", &()).await?;
        if !capabilities.iter().any(|c| c == "actions") {
            return Err(zbus::Error::Unsupported);
        }
        let details = if capabilities.iter().any(|c| c == "body-markup") {
            escape(&request.details())
        } else {
            request.details()
        };
        // One stream keeps bus order: servers send ActionInvoked and then
        // NotificationClosed, and separate streams could see the close first.
        let mut signals = proxy.receive_all_signals().await?;
        // Critical urgency keeps the notification on screen until answered.
        let hints = HashMap::from([("urgency", Variant::U8(2))]);
        let id: u32 = proxy
            .call(
                "Notify",
                &(
                    "Litz Audio",
                    0u32,
                    "audio-input-microphone",
                    request.question(),
                    details,
                    ["allow", "Allow", "deny", "Deny"].as_slice(),
                    hints,
                    0i32,
                ),
            )
            .await?;
        tokio::select! {
            answer = answer(&mut signals, id) => return Ok(answer),
            _ = tokio::time::sleep(APPROVAL_WINDOW) => {}
            _ = abandoned => {}
        }
        let _: zbus::Result<()> = proxy.call("CloseNotification", &(id,)).await;
        Ok(Answer::Unanswered)
    }

    /// The person's answer to notification `id`. Signals that cannot be
    /// decoded come from the bus, not from Litz, and are skipped.
    async fn answer(
        signals: &mut (impl futures_lite::Stream<Item = zbus::Message> + Unpin),
        id: u32,
    ) -> Answer {
        while let Some(message) = signals.next().await {
            let header = message.header();
            match header.member().map(|member| member.as_str()) {
                Some("ActionInvoked") => {
                    if let Ok((signal_id, action)) = message.body().deserialize::<(u32, String)>()
                        && signal_id == id
                    {
                        return if action == "allow" {
                            Answer::Allowed
                        } else {
                            Answer::Declined
                        };
                    }
                }
                Some("NotificationClosed") => {
                    if let Ok((signal_id, reason)) = message.body().deserialize::<(u32, u32)>()
                        && signal_id == id
                    {
                        return if reason == DISMISSED_BY_USER {
                            Answer::Declined
                        } else {
                            Answer::Unanswered
                        };
                    }
                }
                _ => (),
            }
        }
        Answer::Unanswered
    }
}

#[cfg(windows)]
pub async fn approve(request: &Request<'_>, abandoned: impl Future<Output = ()>) -> Option<Answer> {
    match toast::ask(&request.question(), &request.details(), abandoned).await {
        Ok(answer) => Some(answer),
        Err(error) => {
            warning!("approval notification failed: {error}");
            None
        }
    }
}

#[cfg(windows)]
mod toast {
    use super::{APPROVAL_WINDOW, Answer, Future, escape};
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::sync::oneshot;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::{DateTime, IReference, PropertyValue, TypedEventHandler};
    use windows::UI::Notifications::{
        NotificationSetting, ToastActivatedEventArgs, ToastDismissalReason,
        ToastDismissedEventArgs, ToastNotification, ToastNotificationManager,
    };
    use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER};
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, CoIncrementMTAUsage, CoRegisterClassObject, IClassFactory,
        IClassFactory_Impl, REGCLS_MULTIPLEUSE,
    };
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
    use windows::Win32::UI::Notifications::{
        INotificationActivationCallback, INotificationActivationCallback_Impl,
        NOTIFICATION_USER_INPUT_DATA,
    };
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    use windows::core::{
        BOOL, Error, GUID, HSTRING, IInspectable, IUnknown, Interface, PCWSTR, Ref, Result,
        implement, w,
    };

    const APP_ID: PCWSTR = w!("LitzAudio");
    const ACTIVATOR: GUID = GUID::from_u128(0xBFD99F34_90AE_4D6D_A33A_6EB4D6FCC2A4);

    /// One slot: `Hub::begin_pairing` lets only one prompt be open at a time.
    static PENDING: Mutex<Option<(u64, oneshot::Sender<Result<Answer>>)>> = Mutex::new(None);

    fn settle(id: u64, answer: Result<Answer>) {
        let mut pending = PENDING.lock().unwrap();
        if pending.as_ref().is_some_and(|(current, _)| *current == id)
            && let Some((_, sender)) = pending.take()
        {
            let _ = sender.send(answer);
        }
    }

    fn reply(arguments: &str) {
        if let Some((choice, id)) = arguments.split_once(' ')
            && let Ok(id) = id.parse()
        {
            settle(
                id,
                Ok(if choice == "allow" {
                    Answer::Allowed
                } else {
                    Answer::Declined
                }),
            );
        }
    }

    /// The notification center drops the toast by itself once the request
    /// expires, even if litzd is gone by then.
    fn expiry() -> Result<IReference<DateTime>> {
        const UNIX_EPOCH_SINCE_1601: i64 = 116_444_736_000_000_000;
        let deadline = std::time::SystemTime::now() + APPROVAL_WINDOW;
        let since_unix = deadline
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| Error::new(E_FAIL, error.to_string()))?;
        let ticks = UNIX_EPOCH_SINCE_1601 + (since_unix.as_nanos() / 100) as i64;
        PropertyValue::CreateDateTime(DateTime {
            UniversalTime: ticks,
        })?
        .cast()
    }

    #[implement(INotificationActivationCallback)]
    struct Activator;

    impl INotificationActivationCallback_Impl for Activator_Impl {
        fn Activate(
            &self,
            _: &PCWSTR,
            arguments: &PCWSTR,
            _: *const NOTIFICATION_USER_INPUT_DATA,
            _: u32,
        ) -> Result<()> {
            if !arguments.is_null() {
                // SAFETY: COM passes a NUL-terminated string valid for this call.
                if let Ok(arguments) = unsafe { arguments.to_string() } {
                    reply(&arguments);
                }
            }
            Ok(())
        }
    }

    #[implement(IClassFactory)]
    struct Factory;

    impl IClassFactory_Impl for Factory_Impl {
        fn CreateInstance(
            &self,
            outer: Ref<IUnknown>,
            iid: *const GUID,
            object: *mut *mut c_void,
        ) -> Result<()> {
            if object.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: COM supplies a writable interface out pointer.
            unsafe { *object = std::ptr::null_mut() };
            if outer.as_ref().is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let activator: INotificationActivationCallback = Activator.into();
            // SAFETY: `iid` and `object` are COM's CreateInstance arguments.
            unsafe { activator.query(iid, object).ok() }
        }

        fn LockServer(&self, _: BOOL) -> Result<()> {
            Ok(())
        }
    }

    fn set(key: PCWSTR, name: PCWSTR, value: &str) -> Result<()> {
        let value: Vec<u16> = value.encode_utf16().chain([0]).collect();
        // SAFETY: `key` and `name` are NUL-terminated or null, and `value` is a
        // live NUL-terminated buffer of the given byte length.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                REG_SZ.0,
                Some(value.as_ptr().cast()),
                (value.len() * 2) as u32,
            )
            .ok()
        }
    }

    fn register() -> Result<()> {
        let exe = std::env::current_exe().map_err(|error| Error::new(E_FAIL, error.to_string()))?;
        let app = w!("Software\\Classes\\AppUserModelId\\LitzAudio");
        set(app, w!("DisplayName"), "Litz Audio")?;
        set(app, w!("CustomActivator"), &format!("{{{ACTIVATOR:?}}}"))?;
        if let Some(icon) = exe
            .parent()
            .map(|dir| dir.join("litz.png"))
            .filter(|icon| icon.is_file())
        {
            set(app, w!("IconUri"), &icon.to_string_lossy())?;
        }
        set(
            w!("Software\\Classes\\CLSID\\{BFD99F34-90AE-4D6D-A33A-6EB4D6FCC2A4}\\LocalServer32"),
            PCWSTR::null(),
            &format!(
                "\"{}\" -ToastActivated",
                exe.with_file_name("litzdw.exe").display()
            ),
        )?;
        // SAFETY: APP_ID is a static NUL-terminated string.
        unsafe { SetCurrentProcessExplicitAppUserModelID(APP_ID) }?;
        // SAFETY: the usage is never released, so the class object registered
        // below stays reachable for the process lifetime.
        unsafe { CoIncrementMTAUsage() }?;
        let factory: IClassFactory = Factory.into();
        // SAFETY: ACTIVATOR is static and COM keeps its own reference to `factory`.
        unsafe {
            CoRegisterClassObject(
                &ACTIVATOR,
                &factory,
                CLSCTX_LOCAL_SERVER,
                REGCLS_MULTIPLEUSE,
            )
        }?;
        Ok(())
    }

    pub async fn ask(
        question: &str,
        details: &str,
        abandoned: impl Future<Output = ()>,
    ) -> Result<Answer> {
        static REGISTERED: Mutex<bool> = Mutex::new(false);
        static NEXT: AtomicU64 = AtomicU64::new(1);
        {
            let mut registered = REGISTERED.lock().unwrap();
            if !*registered {
                register()?;
                *registered = true;
            }
        }
        let notifier =
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from("LitzAudio"))?;
        if notifier
            .Setting()
            .is_ok_and(|setting| setting != NotificationSetting::Enabled)
        {
            return Err(Error::new(E_FAIL, "notifications are turned off"));
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(format!(
            r#"<toast scenario="reminder" launch="deny {id}"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual><actions><action content="Allow" arguments="allow {id}" activationType="foreground"/><action content="Deny" arguments="deny {id}" activationType="foreground"/></actions></toast>"#,
            escape(question),
            escape(details)
        )))?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        toast.SetExpirationTime(&expiry()?)?;
        toast.Activated(&TypedEventHandler::new(|_, args: Ref<IInspectable>| {
            reply(
                &args
                    .ok()?
                    .cast::<ToastActivatedEventArgs>()?
                    .Arguments()?
                    .to_string(),
            );
            Ok(())
        }))?;
        toast.Dismissed(&TypedEventHandler::new(
            move |_, args: Ref<ToastDismissedEventArgs>| {
                if args.ok()?.Reason()? == ToastDismissalReason::UserCanceled {
                    settle(id, Ok(Answer::Declined));
                }
                Ok(())
            },
        ))?;
        toast.Failed(&TypedEventHandler::new(move |_, _| {
            settle(id, Err(E_FAIL.into()));
            Ok(())
        }))?;
        let (sender, answer) = oneshot::channel();
        *PENDING.lock().unwrap() = Some((id, sender));
        notifier.Show(&toast)?;
        let answer = tokio::select! {
            answer = answer => answer.unwrap_or(Ok(Answer::Unanswered)),
            _ = tokio::time::sleep(APPROVAL_WINDOW) => Ok(Answer::Unanswered),
            _ = abandoned => Ok(Answer::Unanswered),
        };
        PENDING.lock().unwrap().take();
        let _ = notifier.Hide(&toast);
        answer
    }
}
