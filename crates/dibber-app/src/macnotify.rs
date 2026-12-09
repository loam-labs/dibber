//! macOS notifications through `UNUserNotificationCenter`, so a click carries
//! the `dibber://` deep link back into the app. Only works from the `.app`
//! bundle (the center needs a bundle id); `available()` says so and the
//! caller falls back to `osascript`.
//!
//! The delegate's click handler pushes the URL into `instance::push`, the
//! same queue `on_open_urls` feeds. Never compiled on other OSes.

use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{AnyThread, define_class};
use objc2_foundation::{NSBundle, NSDictionary, NSError, NSObject, NSObjectProtocol, NSString, ns_string};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationDefaultActionIdentifier,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use std::sync::Once;

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this class has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "DibberNotificationDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        /// Show banners even while the app is in front.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            handler.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List,));
        }

        /// A click (default action) hands its deep link to the window's queue.
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            handler: &block2::DynBlock<dyn Fn()>,
        ) {
            // SAFETY: a plain extern static string constant.
            let default_action = unsafe { UNNotificationDefaultActionIdentifier };
            if response.actionIdentifier().isEqualToString(default_action) {
                let content = response.notification().request().content();
                let info = content.userInfo();
                // SAFETY: we only ever store NSString values (see `show`).
                let info: &NSDictionary<NSString, NSString> =
                    unsafe { &*(&*info as *const NSDictionary as *const NSDictionary<NSString, NSString>) };
                if let Some(url) = info.objectForKey(ns_string!("url")) {
                    crate::instance::push(url.to_string());
                }
            }
            handler.call(());
        }
    }
);

/// True when running from a bundle; `UNUserNotificationCenter` raises
/// without a bundle identifier.
pub fn available() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}

/// Install the delegate and ask for permission, once. Call early at start-up
/// so a click that launched the app is delivered.
pub fn init() {
    static ONCE: Once = Once::new();
    if !available() {
        return;
    }
    ONCE.call_once(|| {
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let delegate: Retained<Delegate> = unsafe { objc2::msg_send![Delegate::alloc(), init] };
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // The center only holds the delegate weakly: keep it for the process's life.
        std::mem::forget(delegate);
        let done = block2::RcBlock::new(|_granted: Bool, _error: *mut NSError| {});
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &done,
        );
    });
}

/// Post one notification whose click opens `url`.
pub fn show(title: &str, body: &str, url: &str) {
    init();
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    let info = NSDictionary::<NSString, NSString>::from_slices(&[ns_string!("url")], &[&*NSString::from_str(url)]);
    // SAFETY: setUserInfo wants the untyped dictionary; the layout is the same
    // and the delegate reads it back as strings.
    unsafe { content.setUserInfo(&*(&*info as *const NSDictionary<NSString, NSString> as *const NSDictionary)) };
    // A unique id per post, so notifications stack instead of replacing each other.
    let id = NSString::from_str(&format!("dibber-{}", std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos())));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
    UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request, None);
}
