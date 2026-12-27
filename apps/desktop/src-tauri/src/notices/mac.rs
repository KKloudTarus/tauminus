// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Notices on macOS. The app hands them over itself and names the agent in the
//! notice, so a click finds it for as long as the notice stands in Notification
//! Center, also when the app started again since, or starts with that click. Only
//! while the app runs with notices off, and has shown none since it started, does
//! a click on an older one just bring it to the front: see [`listen`].
//!
//! The plugin's way there, `notify-rust`, reports no click on a notice without
//! a button. For one with a button it keeps a thread, and asks the system twice
//! a second on the main thread, until the notice is gone.

#![expect(
    unsafe_code,
    reason = "an Objective-C delegate, and the values a notice carries"
)]
#![expect(
    deprecated,
    reason = "the API the plugin uses too; its successor first asks the person for leave"
)]

use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread as _, ClassType as _, DefinedClass as _, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplicationDidFinishLaunchingNotification, NSApplicationLaunchUserNotificationKey,
};
use objc2_foundation::{
    NSBundle, NSDictionary, NSNotification, NSNotificationCenter, NSString, NSUUID,
    NSUserNotification, NSUserNotificationCenter, NSUserNotificationCenterDelegate,
    NSUserNotificationDefaultSoundName,
};

use crate::agents::AgentKeyView;

/// Where a notice's values name its agent.
const SESSION: &str = "agentSession";

type Open = Arc<dyn Fn(AgentKeyView) + Send + Sync>;

/// What a click does. Set only where notices go this way: see [`listen`].
static OPEN: OnceLock<Open> = OnceLock::new();

/// The agent of the notice whose click started the app, until [`listen`].
static STARTED_BY: Mutex<Option<AgentKeyView>> = Mutex::new(None);

define_class!(
    // SAFETY: NSObject asks nothing of a subclass, and this one has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "TauminusNoticeDelegate"]
    #[ivars = Open]
    struct Delegate;

    // SAFETY: the protocol asks nothing more.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: the method takes what the protocol says it takes.
    unsafe impl NSUserNotificationCenterDelegate for Delegate {
        #[unsafe(method(userNotificationCenter:didActivateNotification:))]
        fn activated(&self, center: &NSUserNotificationCenter, notice: &NSUserNotification) {
            center.removeDeliveredNotification(notice);
            if let Some(key) = session(notice) {
                self.ivars()(key);
            }
        }
    }

    impl Delegate {
        // Not in the protocol, but sent when the person closes a notice of the
        // style that stays on the screen.
        #[unsafe(method(userNotificationCenter:didDismissAlert:))]
        fn dismissed(&self, center: &NSUserNotificationCenter, notice: &NSUserNotification) {
            center.removeDeliveredNotification(notice);
        }
    }
);

impl Delegate {
    fn new(open: Open) -> Retained<Self> {
        let this = Self::alloc().set_ivars(open);
        // SAFETY: NSObject's init, on an instance with its own values set.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: NSObject asks nothing of a subclass, and this one has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "TauminusLaunchObserver"]
    struct Launch;

    impl Launch {
        #[unsafe(method(launched:))]
        fn launched(&self, launch: &NSNotification) {
            let Some(key) = started_by(launch) else {
                return;
            };
            match OPEN.get() {
                Some(open) => open(key),
                None => *STARTED_BY.lock().unwrap_or_else(PoisonError::into_inner) = Some(key),
            }
        }
    }
);

impl Launch {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: NSObject's init, on an instance with its own values set.
        unsafe { msg_send![super(this), init] }
    }
}

/// Before the app runs. The system tells of a click that starts the app only
/// as it tells that the launch is over, and Tauri does not pass that on.
pub(crate) fn watch_launch() {
    let observer = Retained::into_raw(Launch::new());
    // SAFETY: the observer has the method, and is never released.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
            &*observer,
            sel!(launched:),
            Some(NSApplicationDidFinishLaunchingNotification),
            None,
        );
    }
}

fn started_by(launch: &NSNotification) -> Option<AgentKeyView> {
    // SAFETY: a constant of the framework.
    let key = unsafe { NSApplicationLaunchUserNotificationKey };
    let notice = launch.userInfo()?.objectForKey(key)?;
    session(&*notice.downcast::<NSUserNotification>().ok()?)
}

/// From now on the app shows its notices itself, and `open` gets the agent of
/// a clicked one. With notices `on`, clicks on those from before this start
/// count at once. Without, the system hears of the app with its first notice,
/// as it may ask the person whether the app may show any.
pub(super) fn listen(on: bool, open: impl Fn(AgentKeyView) + Send + Sync + 'static) {
    let bundled = NSBundle::mainBundle().bundleIdentifier().is_some();
    if !shows(tauri::is_dev(), bundled) {
        return;
    }
    let open: Open = Arc::new(open);
    if OPEN.set(Arc::clone(&open)).is_ok() && on {
        let _ = center();
    }
    let started = STARTED_BY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(key) = started {
        open(key);
    }
}

/// The system shows notices only of an app bundle. Without one, as in a
/// development build, the plugin goes on.
fn shows(dev: bool, bundled: bool) -> bool {
    bundled && !dev
}

/// The system's center, which tells the app of clicks from the first call on.
fn center() -> Option<Retained<NSUserNotificationCenter>> {
    static TOLD: Once = Once::new();
    // SAFETY: the method takes nothing, and may answer with nothing.
    let center: Option<Retained<NSUserNotificationCenter>> = unsafe {
        msg_send![
            NSUserNotificationCenter::class(),
            defaultUserNotificationCenter
        ]
    };
    if let (Some(center), Some(open)) = (&center, OPEN.get()) {
        TOLD.call_once(|| {
            let delegate = Retained::into_raw(Delegate::new(Arc::clone(open)));
            // SAFETY: the center does not keep its delegate alive. This one is
            // never released, as the app listens until it ends.
            unsafe { center.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
        });
    }
    center
}

/// Hands a notice to the system. `false` when the plugin is to show it.
pub(super) fn show(title: &str, body: &str, sound: bool, agent: Option<&AgentKeyView>) -> bool {
    if OPEN.get().is_none() {
        return false;
    }
    autoreleasepool(|_| {
        let center = center();
        if let Some(center) = &center {
            center.deliverNotification(&notice(title, body, sound, agent));
        }
        center.is_some()
    })
}

fn notice(
    title: &str,
    body: &str,
    sound: bool,
    agent: Option<&AgentKeyView>,
) -> Retained<NSUserNotification> {
    let notice = NSUserNotification::new();
    notice.setIdentifier(Some(&NSUUID::UUID().UUIDString()));
    notice.setTitle(Some(&NSString::from_str(title)));
    notice.setInformativeText(Some(&NSString::from_str(body)));
    notice.setHasActionButton(false);
    if sound {
        // SAFETY: a constant of the framework.
        notice.setSoundName(Some(unsafe { NSUserNotificationDefaultSoundName }));
    }
    if let Some(key) = agent.and_then(|key| serde_json::to_string(key).ok()) {
        let key: Retained<AnyObject> = NSString::from_str(&key).into();
        let info = NSDictionary::from_retained_objects(&[&*NSString::from_str(SESSION)], &[key]);
        // SAFETY: a string is one of the values a notice can carry.
        unsafe { notice.setUserInfo(Some(&info)) };
    }
    notice
}

/// The agent a notice names.
fn session(notice: &NSUserNotification) -> Option<AgentKeyView> {
    let key = notice
        .userInfo()?
        .objectForKey(&NSString::from_str(SESSION))?;
    serde_json::from_str(&key.downcast::<NSString>().ok()?.to_string()).ok()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    define_class!(
        // SAFETY: NSObject asks nothing of a subclass, and this one has no Drop.
        #[unsafe(super(NSObject))]
        #[name = "TauminusTestNoticeCenter"]
        #[ivars = Cell<usize>]
        struct Center;

        impl Center {
            #[unsafe(method(removeDeliveredNotification:))]
            fn remove(&self, _: &NSUserNotification) {
                self.ivars().set(self.ivars().get() + 1);
            }
        }
    );

    impl Center {
        fn new() -> Retained<Self> {
            let this = Self::alloc().set_ivars(Cell::new(0));
            // SAFETY: NSObject's init, on an instance with its own values set.
            unsafe { msg_send![super(this), init] }
        }
    }

    fn agent(id: &str) -> AgentKeyView {
        AgentKeyView {
            host_id: Some("build".into()),
            instance: "7c0e".into(),
            runtime_id: id.into(),
        }
    }

    #[test]
    fn a_click_opens_the_agent_the_notice_names() {
        let opened = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&opened);
        let delegate = Delegate::new(Arc::new(move |key| seen.lock().unwrap().push(key)));
        let activated = sel!(userNotificationCenter:didActivateNotification:);
        assert!(delegate.respondsToSelector(activated));
        let center = Center::new();
        let click = |notice: &NSUserNotification| {
            // SAFETY: the method as the protocol has it. It only sends the
            // center the one message that this stand-in answers.
            unsafe {
                let () = msg_send![&delegate, userNotificationCenter: &*center, didActivateNotification: notice];
            }
        };

        let question = "Tauminus - Needs input";
        click(&notice(question, "Codex", true, Some(&agent("one"))));
        click(&notice("Transfer completed", "This computer", false, None));
        click(&notice(question, "Codex", false, Some(&agent("two"))));
        assert_eq!(*opened.lock().unwrap(), [agent("one"), agent("two")]);
        assert_eq!(center.ivars().get(), 3, "each clicked notice is taken away");

        let closed = notice(question, "Codex", false, Some(&agent("three")));
        // SAFETY: as above.
        unsafe {
            let () =
                msg_send![&delegate, userNotificationCenter: &*center, didDismissAlert: &*closed];
        }
        assert_eq!(center.ivars().get(), 4, "and so is a closed one");
        assert_eq!(opened.lock().unwrap().len(), 2, "which opens nothing");
    }

    #[test]
    fn a_click_that_starts_the_app_waits_for_it() {
        let launch = |clicked: Option<&NSUserNotification>| {
            // SAFETY: constants of the framework, and values as it gives them.
            unsafe {
                let info = clicked.map(|notice| {
                    let notice: &AnyObject = notice;
                    NSDictionary::from_slices(&[NSApplicationLaunchUserNotificationKey], &[notice])
                });
                NSNotification::notificationWithName_object_userInfo(
                    NSApplicationDidFinishLaunchingNotification,
                    None,
                    info.as_ref().map(|info| info.cast_unchecked()),
                )
            }
        };
        assert_eq!(started_by(&launch(None)), None);
        let transfer = notice("Transfer completed", "This computer", false, None);
        assert_eq!(started_by(&launch(Some(&transfer))), None);

        let question = notice(
            "Tauminus - Needs input",
            "Codex",
            false,
            Some(&agent("one")),
        );
        // SAFETY: the method as the class has it.
        unsafe {
            let () = msg_send![&Launch::new(), launched: &*launch(Some(&question))];
        }
        assert_eq!(STARTED_BY.lock().unwrap().take(), Some(agent("one")));
    }

    #[test]
    fn a_notice_says_what_it_was_given() {
        let text = |value: Option<Retained<NSString>>| value.map(|value| value.to_string());
        let loud = notice("Tauminus - Needs input", "Codex \u{b7} shop", true, None);
        assert_eq!(
            text(loud.title()).as_deref(),
            Some("Tauminus - Needs input")
        );
        assert_eq!(
            text(loud.informativeText()).as_deref(),
            Some("Codex \u{b7} shop")
        );
        assert!(loud.soundName().is_some());
        assert!(notice("a", "b", false, None).soundName().is_none());
        assert_ne!(
            text(loud.identifier()),
            text(notice("a", "b", true, None).identifier())
        );
    }

    #[test]
    fn only_an_app_bundle_shows_its_notices_itself() {
        assert!(shows(false, true));
        assert!(!shows(true, true));
        assert!(!shows(false, false));

        // Tests run without a bundle.
        listen(true, |_| {});
        assert!(OPEN.get().is_none());
        assert!(!show("Transfer completed", "This computer", false, None));
    }
}
