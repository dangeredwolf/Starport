//! Whether it is the owner of the account who is using it, which is up to polkit. Depending on how the system is set
//! up, it asks for a fingerprint, a password or something else.

use std::{collections::HashMap, pin::pin};

use futures_util::future::{Either, select};
use gtk::{gio, glib, prelude::*};
use starport_app::Presence;
use tokio::sync::oneshot;

/// It comes with the packages, see Packaging. Without that, polkit does not know what this is about.
const ACTION: &str = "com.dangeredwolf.starport.connect";
const ALLOW_USER_INTERACTION: u32 = 1;

/// Whether somebody has said no, how is up to them, and whatever else polkit has to say.
type Verdict = (bool, bool, HashMap<String, String>);

fn call(
    bus: &gio::DBusConnection,
    method: &str,
    arguments: &glib::Variant,
) -> impl Future<Output = Result<glib::Variant, glib::Error>> + use<> {
    bus.call_future(
        Some("org.freedesktop.PolicyKit1"),
        "/org/freedesktop/PolicyKit1/Authority",
        "org.freedesktop.PolicyKit1.Authority",
        method,
        Some(arguments),
        None,
        gio::DBusCallFlags::NONE,
        // The user may take as long as they want.
        i32::MAX,
    )
}

/// Goes on until there is an answer, or until nobody wants to know any more.
pub async fn confirm(mut reply: oneshot::Sender<Option<Presence>>) {
    let bus = match gio::bus_get_future(gio::BusType::System).await {
        Ok(bus) => bus,
        Err(error) => {
            tracing::warn!(%error, "cannot ask polkit");
            let _ = reply.send(Some(Presence::Unavailable));
            return;
        }
    };
    // There can be several at the same time.
    let id = format!("starport-{}", glib::uuid_string_random());
    let us = bus.unique_name().unwrap_or_default().to_string();
    let subject = ("system-bus-name", HashMap::from([("name", us.to_variant())]));
    let details = HashMap::<String, String>::new();
    let arguments = (subject, ACTION, details, ALLOW_USER_INTERACTION, &id).to_variant();
    let answer = match select(
        pin!(call(&bus, "CheckAuthorization", &arguments)),
        pin!(reply.closed()),
    )
    .await
    {
        Either::Left((answer, _)) => answer,
        Either::Right(_) => {
            let _ = call(&bus, "CancelCheckAuthorization", &(id,).to_variant()).await;
            return;
        }
    };
    let presence = match answer.map(|answer| answer.get::<(Verdict,)>()) {
        Ok(Some((verdict,))) => read(&verdict),
        Ok(None) => Presence::Unavailable,
        Err(error) => {
            tracing::warn!(%error, "polkit does not say who is there");
            Presence::Unavailable
        }
    };
    let _ = reply.send(Some(presence));
}

fn read((is_authorized, is_challenge, details): &Verdict) -> Presence {
    match (is_authorized, is_challenge) {
        (true, _) => Presence::Confirmed,
        // It would take a question, but there is nobody in this session who asks them.
        (false, true) if !details.contains_key("polkit.dismissed") => Presence::Unavailable,
        (false, _) => Presence::Declined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clear_yes_counts() {
        let dismissed = HashMap::from([("polkit.dismissed".to_owned(), "true".to_owned())]);
        assert_eq!(read(&(true, false, HashMap::new())), Presence::Confirmed);
        assert_eq!(read(&(false, false, HashMap::new())), Presence::Declined);
        assert_eq!(read(&(false, false, dismissed.clone())), Presence::Declined);
        assert_eq!(read(&(false, true, dismissed)), Presence::Declined);
        assert_eq!(read(&(false, true, HashMap::new())), Presence::Unavailable);
    }

    #[test]
    fn says_what_polkit_expects() {
        let subject = ("system-bus-name", HashMap::from([("name", ":1.2".to_variant())]));
        let arguments = (subject, ACTION, HashMap::<String, String>::new(), 1u32, "id");
        assert_eq!(arguments.to_variant().type_().as_str(), "((sa{sv})sa{ss}us)");
        assert_eq!(Verdict::static_variant_type().as_str(), "(bba{ss})");
        let policy = include_str!("../Packaging/com.dangeredwolf.starport.policy");
        assert!(policy.contains(&format!("<action id=\"{ACTION}\">")));
    }
}
