use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use log::debug;
use tokio::sync::mpsc;
use zbus::fdo::DBusProxy;
use zbus::message::Type;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream};

use super::feedback::{Feedback, Update};
use crate::config::Config;

const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const BACKLIGHT: &str = "org.freedesktop.UPower.KbdBacklight";
const BACKLIGHT_PATH: &str = "/org/freedesktop/UPower/KbdBacklight";
const LOGIND: &str = "org.freedesktop.login1";
struct Brightness {
    level: i32,
    max: i32,
}

impl Brightness {
    fn update(&mut self, level: i32, source: &str) -> Option<u8> {
        if self.max <= 0 || !(0..=self.max).contains(&level) {
            return None;
        }
        let changed = self.level != level;
        self.level = level;
        if !changed || source != "internal" {
            return None;
        }
        let max = i64::from(self.max);
        u8::try_from((i64::from(level) * 100 + max / 2) / max).ok()
    }
}

type Backlights = HashMap<String, Brightness>;

async fn backlights(connection: &Connection, bus: &DBusProxy<'_>) -> zbus::Result<Backlights> {
    if !bus.name_has_owner(UPOWER.try_into()?).await? {
        return Ok(HashMap::new());
    }
    let paths = match connection
        .call_method(
            Some(UPOWER),
            UPOWER_PATH,
            Some(UPOWER),
            "EnumerateKbdBacklights",
            &(),
        )
        .await
    {
        Ok(reply) => reply.body().deserialize::<Vec<OwnedObjectPath>>()?,
        Err(zbus::Error::MethodError(name, _, _))
            if name == "org.freedesktop.DBus.Error.UnknownMethod" =>
        {
            vec![OwnedObjectPath::try_from(BACKLIGHT_PATH)?]
        }
        Err(err) => return Err(err),
    };
    let mut levels = HashMap::new();
    for path in paths {
        let backlight =
            zbus::Proxy::new_owned(connection.clone(), UPOWER, path.clone(), BACKLIGHT).await?;
        let Ok(max) = backlight.call::<_, _, i32>("GetMaxBrightness", &()).await else {
            continue;
        };
        if max > 0
            && let Ok(level) = backlight.call::<_, _, i32>("GetBrightness", &()).await
        {
            levels.insert(path.to_string(), Brightness { level, max });
        }
    }
    debug!("Watching {} UPower keyboard backlight(s)", levels.len());
    Ok(levels)
}

async fn watch(connection: &Connection, feedback: &mpsc::Sender<u8>) -> zbus::Result<()> {
    let bus = DBusProxy::new(connection).await?;
    let mut owners = bus
        .receive_name_owner_changed_with_args(&[(0, UPOWER)])
        .await?;
    let mut changes = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(UPOWER)?
            .interface(BACKLIGHT)?
            .member("BrightnessChangedWithSource")?
            .path_namespace(BACKLIGHT_PATH)?
            .build(),
        connection,
        Some(32),
    )
    .await?;
    let mut sleep = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(LOGIND)?
            .interface("org.freedesktop.login1.Manager")?
            .member("PrepareForSleep")?
            .path("/org/freedesktop/login1")?
            .build(),
        connection,
        Some(8),
    )
    .await?;

    let mut levels = backlights(connection, &bus).await?;
    let mut sleeping = false;
    let mut last_reset = None;
    loop {
        tokio::select! {
            biased;
            message = sleep.next() => {
                let Some(message) = message else { return Ok(()) };
                let message = message?;
                sleeping = message.body().deserialize()?;
                last_reset = last_reset.max(Some(message.recv_position()));
                levels = if sleeping { HashMap::new() } else {
                    backlights(connection, &bus).await?
                };
            }
            owner = owners.next() => {
                let Some(owner) = owner else { return Ok(()) };
                last_reset = last_reset.max(Some(owner.message().recv_position()));
                if sleeping || owner.args()?.new_owner().as_ref().is_none() {
                    levels.clear();
                } else {
                    levels = backlights(connection, &bus).await?;
                }
            }
            message = changes.next() => {
                let Some(message) = message else { return Ok(()) };
                let message = message?;
                if sleeping || last_reset.is_some_and(|reset| message.recv_position() < reset) {
                    continue;
                }
                let header = message.header();
                let Some(path) = header.path() else { continue };
                let (level, source) = message.body().deserialize::<(i32, String)>()?;
                if let Some(percent) = levels.get_mut(path.as_str())
                    .and_then(|backlight| backlight.update(level, &source))
                {
                    debug!("Keyboard backlight changed to {percent}% via UPower");
                    if feedback.send(percent).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }
}

pub(super) async fn run(config: Arc<Mutex<Config>>) {
    let (tx, mut rx) = mpsc::channel(8);
    let observe = async {
        loop {
            let result = match Connection::system().await {
                Ok(connection) => watch(&connection, &tx).await,
                Err(error) => Err(error),
            };
            debug!("UPower keyboard backlight connection ended: {result:?}");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    let present = async {
        let mut feedback = Feedback::new();
        while let Some(percent) = rx.recv().await {
            if config
                .lock()
                .is_ok_and(|config| config.notifications.keyboard_backlight)
            {
                feedback.show(Update::Keyboard(percent)).await;
            }
        }
    };
    tokio::join!(observe, present);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_changed_internal_levels_with_the_device_maximum() {
        let mut brightness = Brightness { level: 0, max: 3 };
        assert_eq!(brightness.update(0, "internal"), None);
        assert_eq!(brightness.update(1, "internal"), Some(33));
        assert_eq!(brightness.update(1, "internal"), None);
        assert_eq!(brightness.update(2, "external"), None);
        assert_eq!(brightness.update(2, "internal"), None);
        assert_eq!(brightness.update(4, "internal"), None);
        assert_eq!(brightness.update(-1, "internal"), None);
        assert_eq!(brightness.update(3, "internal"), Some(100));
        assert_eq!(brightness.update(2, "internal"), Some(67));
        assert_eq!(brightness.update(0, "internal"), Some(0));
    }
}

#[cfg(test)]
mod dbus_tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    use tokio::sync::Notify;
    use tokio::time::timeout;
    use zbus::connection::Builder;

    use super::*;

    const DEVICE: &str = "/org/freedesktop/UPower/KbdBacklight/mock";
    const TEST_TIMEOUT: Duration = Duration::from_secs(3);

    pub(super) struct PrivateBus(Child);

    impl PrivateBus {
        pub(super) fn start() -> (Self, String) {
            let mut bus = Self(
                Command::new("dbus-daemon")
                    .args([
                        "--session", "--nofork", "--print-address=1",
                    ])
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let mut address = String::new();
            BufReader::new(bus.0.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            (bus, address.trim().to_owned())
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            self.0.kill().ok();
            self.0.wait().ok();
        }
    }

    struct MockUPower(AtomicBool);

    #[zbus::interface(name = "org.freedesktop.UPower")]
    impl MockUPower {
        fn enumerate_kbd_backlights(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
            if self.0.swap(false, Ordering::Relaxed) {
                return Err(zbus::fdo::Error::Failed("Backlights unavailable".into()));
            }
            Ok(vec![DEVICE.try_into().unwrap()])
        }
    }

    #[derive(Clone, Default)]
    struct MockBacklight {
        level: Arc<AtomicI32>,
        read: Arc<Notify>,
    }

    #[zbus::interface(name = "org.freedesktop.UPower.KbdBacklight")]
    impl MockBacklight {
        fn get_brightness(&self) -> i32 {
            let level = self.level.load(Ordering::Relaxed);
            self.read.notify_one();
            level
        }

        fn get_max_brightness(&self) -> i32 {
            3
        }
    }

    impl MockBacklight {
        async fn emit(&self, server: &Connection, level: i32, source: &str) {
            self.level.store(level, Ordering::Relaxed);
            for path in [
                DEVICE, BACKLIGHT_PATH,
            ] {
                server
                    .emit_signal(
                        None::<&str>,
                        path,
                        BACKLIGHT,
                        "BrightnessChangedWithSource",
                        &(level, source),
                    )
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn defers_to_existing_keyboard_osd_and_handles_missing_notifications() {
        use super::super::feedback::DESKTOP_BRIGHTNESS_SERVICES;

        let (_bus, address) = PrivateBus::start();
        let client = Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let desktop = Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let mut feedback = Feedback {
            session: Some(client),
            last_notification: Some((desktop.unique_name().unwrap().to_owned(), 1)),
            ..Feedback::default()
        };
        for service in DESKTOP_BRIGHTNESS_SERVICES {
            desktop.request_name(service).await.unwrap();
            feedback.show(Update::Keyboard(33)).await;
            assert!(feedback.last_notification.is_some());
            desktop.release_name(service).await.unwrap();
        }
        feedback.show(Update::Keyboard(33)).await;
        assert!(feedback.last_notification.is_none());
    }

    #[tokio::test]
    async fn routes_confirmed_events_across_suspend_and_service_restart() {
        let (_bus, address) = PrivateBus::start();
        let client = Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let backlight = MockBacklight::default();
        let server = Builder::address(address.as_str())
            .unwrap()
            .name(UPOWER)
            .unwrap()
            .name(LOGIND)
            .unwrap()
            .serve_at(UPOWER_PATH, MockUPower(AtomicBool::new(true)))
            .unwrap()
            .serve_at(DEVICE, backlight.clone())
            .unwrap()
            .build()
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        assert!(
            timeout(TEST_TIMEOUT, watch(&client, &tx))
                .await
                .unwrap()
                .is_err()
        );
        let task = tokio::spawn(async move {
            watch(&client, &tx).await.unwrap();
        });

        timeout(TEST_TIMEOUT, backlight.read.notified())
            .await
            .unwrap();
        backlight.emit(&server, 1, "internal").await;
        backlight.emit(&server, 1, "internal").await;
        backlight.emit(&server, 2, "external").await;
        backlight.emit(&server, 3, "internal").await;
        assert_eq!(timeout(TEST_TIMEOUT, rx.recv()).await.unwrap(), Some(33));
        assert_eq!(timeout(TEST_TIMEOUT, rx.recv()).await.unwrap(), Some(100));

        server
            .emit_signal(
                None::<&str>,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                &(true,),
            )
            .await
            .unwrap();
        backlight.emit(&server, 0, "internal").await;
        backlight.emit(&server, 1, "internal").await;
        server
            .emit_signal(
                None::<&str>,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                &(false,),
            )
            .await
            .unwrap();
        timeout(TEST_TIMEOUT, backlight.read.notified())
            .await
            .unwrap();
        backlight.emit(&server, 1, "internal").await;
        backlight.emit(&server, 2, "internal").await;
        assert_eq!(timeout(TEST_TIMEOUT, rx.recv()).await.unwrap(), Some(67));

        server.release_name(UPOWER).await.unwrap();
        backlight.level.store(3, Ordering::Relaxed);
        server.request_name(UPOWER).await.unwrap();
        timeout(TEST_TIMEOUT, backlight.read.notified())
            .await
            .unwrap();
        backlight.emit(&server, 3, "internal").await;
        backlight.emit(&server, 0, "internal").await;
        assert_eq!(timeout(TEST_TIMEOUT, rx.recv()).await.unwrap(), Some(0));

        assert!(
            timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err()
        );
        task.abort();
    }
}
