//! Display power and end actions owned by one authenticated remote connection.

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::display::CGDisplay;
use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

use crate::config::DisconnectAction;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    fn CGGetOnlineDisplayList(max_displays: u32, displays: *mut u32, count: *mut u32) -> i32;
}

#[derive(Debug, PartialEq, Eq)]
struct EndActions {
    lock: bool,
    sleep: bool,
}

impl EndActions {
    fn resolve(action: DisconnectAction, locked: Option<bool>, asleep: Option<bool>) -> Self {
        use DisconnectAction::*;
        Self {
            lock: matches!(action, Lock | LockAndSleepDisplay)
                || (action == Restore && locked == Some(true)),
            sleep: matches!(action, SleepDisplay | LockAndSleepDisplay)
                || (action == Restore && asleep == Some(true)),
        }
    }
}

/// Survives display stream rebuilds, and finishes only after remote input is released.
pub(crate) struct DisplaySession {
    power: Option<DisplayPower>,
    actions: EndActions,
}

impl DisplaySession {
    pub(crate) fn begin(action: DisconnectAction) -> Self {
        // Snapshot before power assertions or queued remote input can wake/unlock the Mac.
        let (locked, asleep) = if action == DisconnectAction::Restore {
            let locked = screen_locked();
            let asleep = displays_asleep();
            if locked.is_none() || asleep.is_none() {
                tracing::warn!(
                    ?locked,
                    ?asleep,
                    "Could not read all pre-connection screen state"
                );
            }
            (locked, asleep)
        } else {
            (None, None)
        };
        let actions = EndActions::resolve(action, locked, asleep);
        tracing::debug!(?action, ?actions, "Remote connection display policy");
        Self {
            power: DisplayPower::acquire()
                .map_err(|error| tracing::warn!(%error, "Display power request failed"))
                .ok(),
            actions,
        }
    }

    pub(crate) async fn finish(&mut self) {
        // Neither our keep-awake assertion nor remote key releases may follow sleep.
        drop(self.power.take());
        if self.actions.lock && screen_locked() != Some(true) {
            match lock_screen() {
                Ok(()) => {
                    // Locking is asynchronous and can light the display. Wait for the
                    // lock transition before requesting sleep when both are selected.
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while screen_locked() != Some(true) {
                        if tokio::time::Instant::now() >= deadline {
                            tracing::warn!(
                                "Screen lock could not be confirmed after the lock shortcut"
                            );
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "Failed to lock the screen after remote control")
                }
            }
        }
        if self.actions.sleep {
            // This requests display sleep only; it does not change power settings.
            match tokio::process::Command::new("/usr/bin/pmset")
                .arg("displaysleepnow")
                .status()
                .await
            {
                Ok(status) if status.success() => {
                    tracing::info!("Requested display sleep after remote control")
                }
                Ok(status) => tracing::warn!(%status, "Display sleep request failed"),
                Err(error) => tracing::warn!(%error, "Could not request display sleep"),
            }
        }
    }
}

fn screen_locked() -> Option<bool> {
    let dictionary = unsafe { CGSessionCopyCurrentDictionary() };
    if dictionary.is_null() {
        return None;
    }
    let dictionary: CFDictionary<CFString, CFType> =
        unsafe { CFDictionary::wrap_under_create_rule(dictionary) };
    // This key is not a documented CoreGraphics contract. Current macOS omits it
    // for an unlocked session; a future incompatible value remains unknown.
    let key = CFString::new("CGSSessionScreenIsLocked");
    match dictionary.find(&key) {
        Some(value) => value.downcast::<CFBoolean>().map(bool::from),
        None => Some(false),
    }
}

fn displays_asleep() -> Option<bool> {
    // Sleeping displays are online but need not be in the active/drawable list.
    let mut count = 0;
    if unsafe { CGGetOnlineDisplayList(0, std::ptr::null_mut(), &mut count) } != 0 || count == 0 {
        return None;
    }
    let mut displays = vec![0; count as usize];
    if unsafe { CGGetOnlineDisplayList(count, displays.as_mut_ptr(), &mut count) } != 0 {
        return None;
    }
    displays.truncate(count as usize);
    // Sleep is system-wide, so restore it only if every online display was asleep.
    Some(
        !displays.is_empty()
            && displays
                .into_iter()
                .all(|id| CGDisplay::new(id).is_asleep()),
    )
}

fn lock_screen() -> Result<()> {
    if !macrdp_input::check_accessibility_permission() {
        bail!("Accessibility permission is required for the macOS lock shortcut");
    }
    let source = CGEventSource::new(CGEventSourceStateID::Private)
        .map_err(|_| anyhow!("Failed to create the lock shortcut event source"))?;
    // macOS Control-Command-Q. Post directly, bypassing remote keyboard mappings.
    let down = CGEvent::new_keyboard_event(source.clone(), 0x0c, true)
        .map_err(|_| anyhow!("Failed to create the lock shortcut key down"))?;
    let up = CGEvent::new_keyboard_event(source, 0x0c, false)
        .map_err(|_| anyhow!("Failed to create the lock shortcut key up"))?;
    down.set_flags(CGEventFlags::CGEventFlagControl | CGEventFlags::CGEventFlagCommand);
    up.set_flags(CGEventFlags::empty());
    down.post(CGEventTapLocation::HID);
    up.post(CGEventTapLocation::HID);
    Ok(())
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: CFStringRef,
        level: u32,
        name: CFStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionDeclareUserActivity(
        name: CFStringRef,
        user_type: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

struct Assertion(u32);

impl Drop for Assertion {
    fn drop(&mut self) {
        // The activity assertion may already have expired. Releasing our own ID is safe
        // in either case, and never changes the user's configured sleep timers.
        unsafe {
            IOPMAssertionRelease(self.0);
        }
    }
}

/// Released before end actions, or when the owning connection is dropped.
struct DisplayPower {
    _awake: Assertion,
    _activity: Assertion,
}

impl DisplayPower {
    /// Call only after RDP authentication, before querying capturable displays.
    fn acquire() -> Result<Self> {
        let name = CFString::new("macrdp authenticated remote desktop");
        let assertion_type = CFString::new("PreventUserIdleDisplaySleep");
        let mut awake_id = 0;
        // kIOPMAssertionLevelOn = 255. All CF objects outlive their synchronous calls.
        let result = unsafe {
            IOPMAssertionCreateWithName(
                assertion_type.as_concrete_TypeRef(),
                255,
                name.as_concrete_TypeRef(),
                &mut awake_id,
            )
        };
        if result != 0 {
            bail!("Failed to keep the remote display awake (IOKit {result:#x})");
        }
        let awake = Assertion(awake_id);

        // PreventUserIdleDisplaySleep alone cannot wake an already sleeping display.
        // kIOPMUserActiveRemote = 1 requests framebuffer/GPU access for a remote user.
        let mut activity_id = 0;
        let result = unsafe {
            IOPMAssertionDeclareUserActivity(name.as_concrete_TypeRef(), 1, &mut activity_id)
        };
        if result != 0 {
            bail!("Failed to wake the remote display (IOKit {result:#x})");
        }

        Ok(Self {
            _awake: awake,
            _activity: Assertion(activity_id),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_actions_preserve_selection_and_restore_only_recorded_state() {
        use DisconnectAction::*;
        for (action, lock, sleep) in [
            (None, false, false),
            (SleepDisplay, false, true),
            (Lock, true, false),
            (LockAndSleepDisplay, true, true),
        ] {
            for before in [Some(false), Some(true), Option::None] {
                assert_eq!(
                    EndActions::resolve(action, before, before),
                    EndActions { lock, sleep }
                );
            }
        }
        for locked in [Some(false), Some(true), Option::None] {
            for asleep in [Some(false), Some(true), Option::None] {
                assert_eq!(
                    EndActions::resolve(Restore, locked, asleep),
                    EndActions {
                        lock: locked == Some(true),
                        sleep: asleep == Some(true)
                    },
                );
            }
        }
    }
}
