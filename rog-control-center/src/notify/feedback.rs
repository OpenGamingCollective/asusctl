use std::process::{Command, Stdio};

use log::debug;
use notify_rust::Hint;
use rog_aura::AuraModeNum;
use rog_platform::platform::PlatformProfile;
use zbus::Connection;
use zbus::fdo::{self, DBusProxy};

const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
pub(super) const DESKTOP_BRIGHTNESS_SERVICES: [&str; 2] = [
    "org.kde.Solid.PowerManagement",
    "org.gnome.SettingsDaemon.MediaKeys",
];

#[derive(Clone, Copy, Debug)]
pub(super) enum Update {
    Keyboard(u8),
    Profile(PlatformProfile),
    Aura(AuraModeNum),
}

impl Update {
    fn content(self) -> (&'static str, String, &'static str) {
        match self {
            Self::Keyboard(percent) => (
                "Keyboard backlight",
                format!("{percent}%"),
                "input-keyboard-brightness",
            ),
            Self::Profile(profile) => {
                let text = match profile {
                    PlatformProfile::Balanced => "Balanced",
                    PlatformProfile::Performance => "Performance",
                    PlatformProfile::Quiet => "Quiet",
                    PlatformProfile::LowPower => "Low Power",
                    PlatformProfile::Custom => "Custom",
                };
                (
                    "Power profile",
                    text.to_owned(),
                    "preferences-system-power-management",
                )
            }
            Self::Aura(mode) => ("Aura effect", mode.to_string(), "input-keyboard-brightness"),
        }
    }
}

#[derive(Default)]
pub(super) struct Feedback {
    pub(super) omarchy: bool,
    pub(super) session: Option<Connection>,
    pub(super) last_notification: Option<(zbus::names::OwnedUniqueName, u32)>,
}

impl Feedback {
    pub(super) fn new() -> Self {
        Self {
            omarchy: std::env::var_os("OMARCHY_PATH").is_some(),
            ..Self::default()
        }
    }

    pub(super) async fn show(&mut self, update: Update) {
        if self.session.is_none() {
            self.session = Connection::session().await.ok();
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Ok(bus) = DBusProxy::new(session).await else {
            self.session = None;
            return;
        };
        if matches!(update, Update::Keyboard(_)) {
            // These services already show OSD for UPower's internal events.
            for service in DESKTOP_BRIGHTNESS_SERVICES {
                match bus
                    .name_has_owner(service.try_into().expect("valid service name"))
                    .await
                {
                    Ok(true) => return,
                    Ok(false) => (),
                    Err(error) => {
                        debug!("Could not check desktop keyboard OSD: {error}");
                        self.session = None;
                        self.last_notification = None;
                        return;
                    }
                }
            }
        }

        let (title, text, icon) = update.content();
        if self.omarchy && show_omarchy(update, &text).await {
            return;
        }
        // A replacement ID belongs to the notification server that issued it.
        let service: zbus::names::WellKnownName<'_> =
            NOTIFICATIONS.try_into().expect("valid service name");
        let mut owner = bus.get_name_owner(service.clone().into()).await;
        if matches!(owner, Err(fdo::Error::NameHasNoOwner(_)))
            && bus.start_service_by_name(service.clone(), 0).await.is_ok()
        {
            owner = bus.get_name_owner(service.into()).await;
        }
        let Ok(owner) = owner else {
            self.last_notification = None;
            return;
        };
        let mut notification = super::base_notification(title, &text);
        notification.icon(icon).hint(Hint::Transient(true));
        if let Some((previous_owner, id)) = &self.last_notification
            && *previous_owner == owner
        {
            notification.id(*id);
        }
        match notification.show_async().await {
            Ok(handle) => self.last_notification = Some((owner, handle.id())),
            Err(error) => debug!("Hardware notification failed: {error}"),
        }
    }
}

async fn show_omarchy(update: Update, text: &str) -> bool {
    let request = match update {
        Update::Keyboard(percent) => {
            format!(r#"{{"icon":"keyboard","value":{percent},"max":100}}"#)
        }
        Update::Profile(_) => format!(r#"{{"icon":"power","message":"{text}"}}"#),
        Update::Aura(_) => format!(r#"{{"icon":"keyboard","message":"{text}"}}"#),
    };
    tokio::task::spawn_blocking(move || {
        Command::new("omarchy-shell")
            .args([
                "osd", "show", &request,
            ])
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|output| {
                // The shell may have displayed the OSD before an IPC timeout.
                output.status.success()
                    || output
                        .stderr
                        .starts_with(b"omarchy-shell is not responding")
            })
    })
    .await
    .unwrap_or(false)
}
