use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use log::debug;
use rog_aura::AuraModeNum;
use rog_dbus::DBUS_NAME;
use rog_platform::platform::PlatformProfile;
use tokio::sync::mpsc;
use zbus::fdo::{DBusProxy, ObjectManagerProxy};
use zbus::message::Type;
use zbus::zvariant::OwnedValue;
use zbus::{Connection, MatchRule, MessageStream};

use super::feedback::{Feedback, Update};
use crate::config::Config;

const PLATFORM: &str = "xyz.ljones.Platform";
const PLATFORM_PATH: &str = "/xyz/ljones";
const AURA: &str = "xyz.ljones.Aura";

#[derive(Default)]
struct State {
    profile: Option<PlatformProfile>,
    aura_modes: HashMap<String, AuraModeNum>,
}

impl State {
    async fn read(connection: &Connection, bus: &DBusProxy<'_>) -> zbus::Result<Self> {
        let mut state = Self::default();
        if !bus.name_has_owner(DBUS_NAME.try_into()?).await? {
            return Ok(state);
        }
        let objects = ObjectManagerProxy::new(connection, DBUS_NAME, "/")
            .await?
            .get_managed_objects()
            .await?;
        for (path, interfaces) in objects {
            for (interface, mut properties) in interfaces {
                match interface.as_str() {
                    PLATFORM if path.as_str() == PLATFORM_PATH => {
                        state.profile = take_property(&mut properties, "PlatformProfile");
                    }
                    AURA => {
                        if let Some(mode) = take_property(&mut properties, "LedMode") {
                            state.aura_modes.insert(path.to_string(), mode);
                        }
                    }
                    _ => {}
                }
            }
        }
        debug!(
            "Watching asusd profile={} and {} Aura device(s)",
            state.profile.is_some(),
            state.aura_modes.len()
        );
        Ok(state)
    }

    fn update(
        &mut self,
        path: &str,
        interface: &str,
        mut properties: HashMap<String, OwnedValue>,
    ) -> Option<Update> {
        match interface {
            PLATFORM if path == PLATFORM_PATH => {
                let profile = take_property(&mut properties, "PlatformProfile")?;
                let previous = self.profile.replace(profile)?;
                (profile != previous).then_some(Update::Profile(profile))
            }
            AURA => {
                let mode = take_property(&mut properties, "LedMode")?;
                let previous = self.aura_modes.insert(path.to_owned(), mode)?;
                (mode != previous).then_some(Update::Aura(mode))
            }
            _ => None,
        }
    }
}

fn take_property<T: TryFrom<OwnedValue>>(
    properties: &mut HashMap<String, OwnedValue>,
    property: &str,
) -> Option<T> {
    T::try_from(properties.remove(property)?).ok()
}

async fn watch(connection: &Connection, feedback: &mpsc::Sender<Update>) -> zbus::Result<()> {
    let bus = DBusProxy::new(connection).await?;
    let mut owners = bus
        .receive_name_owner_changed_with_args(&[(0, DBUS_NAME)])
        .await?;
    let mut changes = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS_NAME)?
            .interface("org.freedesktop.DBus.Properties")?
            .member("PropertiesChanged")?
            .path_namespace(PLATFORM_PATH)?
            .build(),
        connection,
        Some(64),
    )
    .await?;
    let mut sleep = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.login1")?
            .interface("org.freedesktop.login1.Manager")?
            .member("PrepareForSleep")?
            .path("/org/freedesktop/login1")?
            .build(),
        connection,
        Some(8),
    )
    .await?;

    let mut state = State::read(connection, &bus).await.unwrap_or_default();
    let mut sleeping = false;
    let mut last_reset = None;
    loop {
        tokio::select! {
            biased;
            message = sleep.next() => {
                let Some(message) = message else { return Ok(()) };
                let message = message?;
                sleeping = message.body().deserialize()?;
                last_reset = Some(message.recv_position());
                state = if sleeping { State::default() } else {
                    State::read(connection, &bus).await.unwrap_or_default()
                };
            }
            owner = owners.next() => {
                let Some(owner) = owner else { return Ok(()) };
                last_reset = Some(owner.message().recv_position());
                state = if sleeping || owner.args()?.new_owner().as_ref().is_none() {
                    State::default()
                } else {
                    State::read(connection, &bus).await.unwrap_or_default()
                };
            }
            message = changes.next() => {
                let Some(message) = message else { return Ok(()) };
                let message = message?;
                if sleeping || last_reset.is_some_and(|reset| message.recv_position() < reset) {
                    continue;
                }
                let header = message.header();
                let Some(path) = header.path() else { continue };
                let (interface, values, _) = message
                    .body()
                    .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()?;
                if let Some(update) = state.update(path.as_str(), &interface, values) {
                    debug!("Confirmed asusd state change: {update:?}");
                    if feedback.send(update).await.is_err() {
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
            debug!("asusd feedback connection ended: {result:?}");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    let present = async {
        let mut feedback = Feedback::new();
        while let Some(update) = rx.recv().await {
            if config
                .lock()
                .is_ok_and(|config| config.notifications.hardware_state)
            {
                feedback.show(update).await;
            }
        }
    };
    tokio::join!(observe, present);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_changed_property_with_a_known_baseline() {
        let mut state = State::default();
        let profile = |profile: PlatformProfile| {
            HashMap::from([(
                "PlatformProfile".to_owned(),
                OwnedValue::from(profile as u32),
            )])
        };
        assert!(
            state
                .update(PLATFORM_PATH, PLATFORM, profile(PlatformProfile::Quiet))
                .is_none()
        );
        assert!(
            state
                .update(PLATFORM_PATH, PLATFORM, profile(PlatformProfile::Quiet))
                .is_none()
        );
        assert!(matches!(
            state.update(
                PLATFORM_PATH,
                PLATFORM,
                profile(PlatformProfile::Performance)
            ),
            Some(Update::Profile(PlatformProfile::Performance))
        ));

        let path = "/xyz/ljones/aura/example";
        let aura = |mode: AuraModeNum| {
            HashMap::from([("LedMode".to_owned(), OwnedValue::from(mode as u32))])
        };
        assert!(
            state
                .update(path, AURA, aura(AuraModeNum::Static))
                .is_none()
        );
        assert!(matches!(
            state.update(path, AURA, aura(AuraModeNum::Breathe)),
            Some(Update::Aura(AuraModeNum::Breathe))
        ));
        assert!(
            state
                .update(path, AURA, aura(AuraModeNum::Breathe))
                .is_none()
        );
    }
}
