//! Process-local launch policy. Stored preferences remain intact on the next normal launch.
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Profile {
    pub enabled: bool,
    pub tray_only: bool,
}

impl Profile {
    fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Self {
        let mut profile = Self::default();
        for arg in args {
            if arg == "--" {
                break;
            }
            if arg == "--eco-tray" {
                profile.tray_only = true;
                profile.enabled = true;
            } else if arg == "--eco" {
                profile.enabled = true;
            }
        }
        profile
    }

    // Reserve one normal admission per independent queue. Neither queue can
    // starve the other, and no running session is evicted on a cap change.
    pub fn limit(self, configured: usize) -> usize {
        if self.enabled {
            configured.min(1)
        } else {
            configured
        }
    }

    pub fn mcp_limit(self) -> usize {
        if self.enabled {
            2
        } else {
            32
        }
    }
}

pub(crate) static PROFILE: LazyLock<Profile> = LazyLock::new(|| {
    if cfg!(feature = "desktop") {
        Profile::parse(std::env::args_os().skip(1))
    } else {
        Profile::default()
    }
});

/// Ask WebView2 to release caches while unfocused without suspending JS
/// listeners. Older runtimes without ICoreWebView2_19 keep their defaults.
#[cfg(windows)]
pub(crate) fn set_window_activity(window: &tauri::WebviewWindow, focused: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows_core::Interface;

    if let Err(error) = window.with_webview(move |webview| {
        let level = if focused {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        };
        // SAFETY: with_webview runs on the controller's owning thread. The
        // interface is queried at runtime and never leaves this callback.
        let result = unsafe {
            webview
                .controller()
                .CoreWebView2()
                .and_then(|view| view.cast::<ICoreWebView2_19>())
                .and_then(|view| view.SetMemoryUsageTargetLevel(level))
        };
        if let Err(error) = result {
            tracing::debug!(%error, "WebView2 memory target unavailable");
        }
    }) {
        tracing::debug!(%error, "Could not dispatch WebView2 memory hint");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eco_launch_policy_is_opt_in() {
        let normal = Profile::parse(["--".into(), "--eco".into()]);
        assert_eq!(normal, Profile::default());
        assert_eq!(normal.limit(16), 16);
        assert_eq!(normal.mcp_limit(), 32);
        let eco = Profile::parse(["--eco".into()]);
        assert!(eco.enabled && !eco.tray_only);
        assert_eq!(eco.limit(10), 1);
        assert_eq!(eco.mcp_limit(), 2);
        let tray = Profile::parse(["--eco-tray".into(), "--eco".into()]);
        assert!(tray.enabled && tray.tray_only);
        assert_eq!(tray.limit(16), 1);
    }
}
