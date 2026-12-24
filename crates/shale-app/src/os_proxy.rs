//! Reads the proxy configured in the OS network settings.
//!
//! Apps started from Finder, the Dock, or the Start menu do not inherit shell
//! variables such as `HTTPS_PROXY`, so on those platforms the OS settings are
//! usually the only place a required proxy is recorded. The rules for applying
//! them live in [`shale_net::proxy_env`]; this module only does the platform
//! query, and never changes a setting.
//!
//! Only static HTTP and HTTPS proxies are supported. SOCKS entries are ignored,
//! and automatic configuration (PAC) scripts are reported in the log once.

#[cfg(any(target_os = "macos", windows))]
use shale_net::proxy_env::{OsProxySettings, install_os_proxy_reader};

/// Makes HTTP clients built from now on honor the OS proxy settings when no
/// proxy environment variable is set. Does nothing on Linux, where desktop
/// sessions export the environment variables instead.
pub fn install() {
    #[cfg(any(target_os = "macos", windows))]
    install_os_proxy_reader(platform::read);
}

/// Logs, once per process, that a PAC script is configured but not evaluated.
#[cfg(any(target_os = "macos", windows))]
fn warn_pac_unsupported() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "the OS uses an automatic proxy configuration (PAC) script, which Shale does not \
             evaluate; set HTTPS_PROXY or a static proxy if direct connections fail"
        );
    });
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;

    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::base::{CFType, TCFType};
    use system_configuration::core_foundation::dictionary::CFDictionary;
    use system_configuration::core_foundation::number::CFNumber;
    use system_configuration::core_foundation::string::{CFString, CFStringRef};
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;
    use system_configuration::sys::schema_definitions::{
        kSCPropNetProxiesExceptionsList, kSCPropNetProxiesExcludeSimpleHostnames,
        kSCPropNetProxiesHTTPEnable, kSCPropNetProxiesHTTPPort, kSCPropNetProxiesHTTPProxy,
        kSCPropNetProxiesHTTPSEnable, kSCPropNetProxiesHTTPSPort, kSCPropNetProxiesHTTPSProxy,
        kSCPropNetProxiesProxyAutoConfigEnable,
    };

    use super::{OsProxySettings, warn_pac_unsupported};

    type ProxyDictionary = CFDictionary<CFString, CFType>;

    pub(super) fn read() -> Option<OsProxySettings> {
        let proxies = SCDynamicStoreBuilder::new("shale").build()?.get_proxies()?;
        let settings = parse(&proxies);
        if settings.is_none()
            // SAFETY: a constant string exported by SystemConfiguration.
            && is_enabled(&proxies, unsafe { kSCPropNetProxiesProxyAutoConfigEnable })
        {
            warn_pac_unsupported();
        }
        settings
    }

    fn parse(proxies: &ProxyDictionary) -> Option<OsProxySettings> {
        // SAFETY: these are constant strings exported by SystemConfiguration,
        // valid for the life of the process.
        let (http, https, exceptions, exclude_simple) = unsafe {
            (
                endpoint(
                    proxies,
                    kSCPropNetProxiesHTTPEnable,
                    kSCPropNetProxiesHTTPProxy,
                    kSCPropNetProxiesHTTPPort,
                ),
                endpoint(
                    proxies,
                    kSCPropNetProxiesHTTPSEnable,
                    kSCPropNetProxiesHTTPSProxy,
                    kSCPropNetProxiesHTTPSPort,
                ),
                string_list(proxies, kSCPropNetProxiesExceptionsList),
                is_enabled(proxies, kSCPropNetProxiesExcludeSimpleHostnames),
            )
        };
        OsProxySettings::new(
            http.as_deref(),
            https.as_deref(),
            exceptions,
            exclude_simple,
        )
    }

    fn is_enabled(proxies: &ProxyDictionary, key: CFStringRef) -> bool {
        number(proxies, key).is_some_and(|value| value != 0)
    }

    fn number(proxies: &ProxyDictionary, key: CFStringRef) -> Option<i32> {
        proxies.find(key)?.downcast::<CFNumber>()?.to_i32()
    }

    fn endpoint(
        proxies: &ProxyDictionary,
        enabled: CFStringRef,
        host: CFStringRef,
        port: CFStringRef,
    ) -> Option<String> {
        if !is_enabled(proxies, enabled) {
            return None;
        }
        let host = proxies.find(host)?.downcast::<CFString>()?.to_string();
        Some(match number(proxies, port) {
            Some(port) if port != 0 => format!("{host}:{port}"),
            _ => host,
        })
    }

    fn string_list(proxies: &ProxyDictionary, key: CFStringRef) -> Vec<String> {
        let Some(list) = proxies
            .find(key)
            .and_then(|value| value.downcast::<CFArray<*const c_void>>())
        else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|item| {
                // SAFETY: arrays in this property-list dictionary hold live
                // CoreFoundation objects, retained here for the downcast.
                let item = unsafe { CFType::wrap_under_get_rule(*item) };
                item.downcast::<CFString>().map(|text| text.to_string())
            })
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use shale_net::proxy_env::SystemProxySnapshot;

        use super::*;

        fn dictionary(entries: Vec<(&str, CFType)>) -> ProxyDictionary {
            let entries: Vec<(CFString, CFType)> = entries
                .into_iter()
                .map(|(key, value)| (CFString::new(key), value))
                .collect();
            CFDictionary::from_CFType_pairs(&entries)
        }

        fn text(value: &str) -> CFType {
            CFString::new(value).as_CFType()
        }

        fn integer(value: i32) -> CFType {
            CFNumber::from(value).as_CFType()
        }

        #[test]
        fn system_settings_dictionary_maps_endpoints_and_exceptions() {
            let exceptions =
                CFArray::from_CFTypes(&[CFString::new("*.local"), CFString::new("169.254/16")]);
            let settings = parse(&dictionary(vec![
                ("HTTPEnable", integer(0)),
                ("HTTPProxy", text("stale.corp")),
                ("HTTPPort", integer(1)),
                ("HTTPSEnable", integer(1)),
                ("HTTPSProxy", text("proxy.corp")),
                ("HTTPSPort", integer(8443)),
                ("ExceptionsList", exceptions.as_CFType()),
                ("ExcludeSimpleHostnames", integer(1)),
            ]))
            .expect("https proxy is enabled");
            let snapshot = SystemProxySnapshot::from_os_settings(settings, "");
            assert_eq!(
                snapshot.os_proxy_url("https", "api.openai.com"),
                Some("http://proxy.corp:8443")
            );
            // A disabled entry keeps its old host in System Settings.
            assert!(!snapshot.intercepts("http", "api.openai.com"));
            assert!(!snapshot.intercepts("https", "printer.local"));
            assert!(!snapshot.intercepts("https", "169.254.1.1"));
            assert!(!snapshot.intercepts("https", "intranet"));
        }

        /// Read-only smoke test of the system call. The host's settings are
        /// unknown, so only the absence of a crash can be checked.
        #[test]
        fn live_settings_can_be_queried() {
            let _ = read();
        }

        #[test]
        fn disabled_or_mistyped_entries_yield_no_proxy() {
            assert!(parse(&dictionary(vec![])).is_none());
            let mistyped = dictionary(vec![
                ("HTTPSEnable", integer(1)),
                ("HTTPSProxy", integer(5)),
                ("ExceptionsList", text("not a list")),
            ]);
            assert!(parse(&mistyped).is_none());
        }
    }
}

#[cfg(windows)]
mod platform {
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

    use super::{OsProxySettings, warn_pac_unsupported};

    const SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    const POLICY: &str = r"Software\Policies\Microsoft\Windows\CurrentVersion\Internet Settings";

    pub(super) fn read() -> Option<OsProxySettings> {
        // The "Make proxy settings per-machine" group policy moves the values
        // from the user hive to the machine hive.
        let per_machine = LOCAL_MACHINE
            .open(POLICY)
            .and_then(|policy| policy.get_u32("ProxySettingsPerUser"))
            .is_ok_and(|per_user| per_user == 0);
        let hive = if per_machine {
            LOCAL_MACHINE
        } else {
            CURRENT_USER
        };
        // A missing key or value means that no proxy was ever configured.
        let settings = hive.open(SETTINGS).ok()?;
        let enabled = settings.get_u32("ProxyEnable").unwrap_or(0) != 0;
        let parsed = enabled
            .then(|| settings.get_string("ProxyServer").ok())
            .flatten()
            .and_then(|server| {
                let bypass = settings.get_string("ProxyOverride").unwrap_or_default();
                OsProxySettings::from_windows_values(&server, &bypass)
            });
        if parsed.is_none() && settings.get_string("AutoConfigURL").is_ok() {
            warn_pac_unsupported();
        }
        parsed
    }
}
