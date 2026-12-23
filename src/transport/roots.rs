//! The certificate authorities that pleb's own TLS client trusts.

use anyhow::Result;
use rustls::RootCertStore;
use rustls_native_certs::CertificateResult;
use std::sync::{Arc, Mutex, OnceLock};

/// Process-wide root CA store, loaded once from the OS trust store.
pub(super) fn shared_native_root_store() -> Result<Arc<RootCertStore>> {
    static STORE: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    static LOADING: Mutex<()> = Mutex::new(());
    load_once(&STORE, &LOADING, || build_store(load_native_certs()))
}

/// Runs `load` for the first caller while the others wait for its result. A failure is not kept,
/// so the next caller tries again.
fn load_once<T: Clone>(
    cell: &OnceLock<T>,
    loading: &Mutex<()>,
    load: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if let Some(value) = cell.get() {
        return Ok(value.clone());
    }
    let _loading = loading.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(value) = cell.get() {
        return Ok(value.clone());
    }
    let value = load()?;
    Ok(cell.get_or_init(|| value).clone())
}

fn build_store(loaded: CertificateResult) -> Result<Arc<RootCertStore>> {
    let mut store = RootCertStore::empty();
    if !loaded.errors.is_empty() {
        crate::log::warn!(
            "native root CA certificate loading errors: {:?}",
            loaded.errors
        );
    }
    let (added, invalid) = store.add_parsable_certificates(loaded.certs);
    if added == 0 {
        let detail = if !loaded.errors.is_empty() {
            loaded
                .errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        } else if invalid > 0 {
            "zero valid certificates found in native root store".to_string()
        } else {
            "no native root CA certificates available".to_string()
        };
        return Err(anyhow::anyhow!("{detail}"));
    }
    Ok(Arc::new(store))
}

fn load_native_certs() -> CertificateResult {
    #[cfg(target_os = "macos")]
    {
        if !named_by_environment() {
            if let Some(certs) = macos::load() {
                let mut result = CertificateResult::default();
                result.certs = certs;
                return result;
            }
        }
    }
    rustls_native_certs::load_native_certs()
}

/// `rustls_native_certs` then reads only the files that these variables name.
#[cfg(target_os = "macos")]
fn named_by_environment() -> bool {
    ["SSL_CERT_FILE", "SSL_CERT_DIR"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

/// Gives the same certificates as `rustls_native_certs`, which asks macOS about each of its
/// roughly 160 system roots in turn and takes about 100 ms. This reads the system trust list and
/// the system roots once each. Anything it does not expect makes it give up, and the caller then
/// uses `rustls_native_certs`.
///
/// One check is left out. macOS also evaluates each listed system root and drops one that it can
/// never accept, such as one whose key it blocks. That block list ships with macOS too, and names
/// no trusted root in macOS 14.2, 15.6 or 26.7.
#[cfg(target_os = "macos")]
mod macos {
    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::data::{CFData, CFDataRef};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use rustls::pki_types::CertificateDer;
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit, SearchResult};
    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::trust_settings::{Domain, TrustSettings, TrustSettingsForCertificate};
    use std::collections::{HashMap, HashSet};

    const SYSTEM_ROOTS: &str = "/System/Library/Keychains/SystemRootCertificates.keychain";
    const ERR_SEC_NO_TRUST_SETTINGS: i32 = -25263;
    /// `kSecTrustSettingsResultDeny`
    const RESULT_DENY: i32 = 3;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        fn SecTrustSettingsCreateExternalRepresentation(
            domain: u32,
            trust_settings: *mut CFDataRef,
        ) -> i32;
    }

    /// A certificate and what one domain says about its use for TLS, if anything specific.
    type Entry = (Vec<u8>, Option<TrustSettingsForCertificate>);

    pub(super) fn load() -> Option<Vec<CertificateDer<'static>>> {
        let user = custom_entries(Domain::User)?;
        let admin = custom_entries(Domain::Admin)?;
        let system = select_roots(trust_list(Domain::System)?, system_roots()?)?;
        Some(merge(user, admin, system))
    }

    /// The trusted certificates. The user's settings override the administrator's, which override
    /// the system's.
    pub(super) fn merge(
        user: Vec<Entry>,
        admin: Vec<Entry>,
        system: Vec<Vec<u8>>,
    ) -> Vec<CertificateDer<'static>> {
        let mut trusted: HashMap<Vec<u8>, bool> = HashMap::new();
        for (cert, setting) in user.into_iter().chain(admin) {
            let trust = matches!(
                setting,
                None | Some(
                    TrustSettingsForCertificate::TrustRoot
                        | TrustSettingsForCertificate::TrustAsRoot
                )
            );
            trusted.entry(cert).or_insert(trust);
        }
        for cert in system {
            trusted.entry(cert).or_insert(true);
        }
        trusted
            .into_iter()
            .filter(|(_, trust)| *trust)
            .map(|(cert, _)| CertificateDer::from(cert))
            .collect()
    }

    /// What the user or an administrator set. Most Macs have none, which costs little to find out.
    fn custom_entries(domain: Domain) -> Option<Vec<Entry>> {
        if trust_list(domain)?.is_empty() {
            return Some(Vec::new());
        }
        let settings = TrustSettings::new(domain);
        settings
            .iter()
            .ok()?
            .map(|cert| {
                let setting = settings.tls_trust_settings_for_certificate(&cert).ok()?;
                Some((cert.to_der(), setting))
            })
            .collect()
    }

    /// What a trust domain says about each certificate, by SHA-1 in upper-case hexadecimal.
    pub(super) type TrustList = HashMap<String, Listed>;

    #[derive(Debug, PartialEq)]
    pub(super) enum Listed {
        /// Trusted as a root for every purpose.
        Root,
        /// Refused for every purpose. Up to macOS 15 the system list names authorities that Apple
        /// has banned, whose certificates are not among the system roots.
        Denied,
        /// Anything else.
        Other,
    }

    fn trust_list(domain: Domain) -> Option<TrustList> {
        let mut data: CFDataRef = std::ptr::null();
        // SAFETY: `data` is a valid out pointer. On success the caller owns the returned object.
        let status =
            unsafe { SecTrustSettingsCreateExternalRepresentation(domain as u32, &mut data) };
        if status == ERR_SEC_NO_TRUST_SETTINGS {
            return Some(TrustList::new());
        }
        if status != 0 || data.is_null() {
            return None;
        }
        // SAFETY: `data` is a CFData that this function owns.
        parse_trust_list(&unsafe { CFData::wrap_under_create_rule(data) })
    }

    /// Reads the format of `SecTrustSettingsCreateExternalRepresentation`.
    pub(super) fn parse_trust_list(data: &CFData) -> Option<TrustList> {
        let (list, _) = core_foundation::propertylist::create_with_data(data.clone(), 0).ok()?;
        // SAFETY: a successful call returns an object that the caller owns.
        let root = dictionary(&unsafe { CFType::wrap_under_create_rule(list) })?;
        let version = root.iter().find(|(key, _)| key == "trustVersion")?;
        if version.1.downcast::<CFNumber>()?.to_i32()? != 1 {
            return None;
        }
        let entries = root.iter().find(|(key, _)| key == "trustList")?;
        dictionary(&entries.1)?
            .into_iter()
            .map(|(fingerprint, entry)| Some((fingerprint, listed(&entry)?)))
            .collect()
    }

    fn listed(entry: &CFType) -> Option<Listed> {
        let mut settings = None;
        for (key, value) in dictionary(entry)? {
            match key.as_str() {
                "issuerName" | "modDate" | "serialNumber" => {}
                "trustSettings" => settings = Some(value),
                _ => return Some(Listed::Other),
            }
        }
        let Some(settings) = settings else {
            return Some(Listed::Root);
        };
        let settings = settings.downcast::<CFArray>()?.get_all_values();
        let [only] = settings[..] else {
            return Some(Listed::Other);
        };
        // SAFETY: a property list holds only CF objects, and `entry` keeps this one alive.
        let only = dictionary(&unsafe { CFType::wrap_under_get_rule(only) })?;
        let denied = matches!(&only[..], [(key, result)] if key == "kSecTrustSettingsResult"
            && result.downcast::<CFNumber>().and_then(|n| n.to_i32()) == Some(RESULT_DENY));
        Some(if denied {
            Listed::Denied
        } else {
            Listed::Other
        })
    }

    /// The entries of a dictionary whose keys are all strings.
    fn dictionary(value: &CFType) -> Option<Vec<(String, CFType)>> {
        let dictionary = value.downcast::<CFDictionary>()?;
        let (keys, values) = dictionary.get_keys_and_values();
        keys.into_iter()
            .zip(values)
            .map(|(key, value)| {
                // SAFETY: a property list holds only CF objects, and `dictionary` keeps them alive
                // while these calls retain them.
                let (key, value) = unsafe {
                    (
                        CFType::wrap_under_get_rule(key),
                        CFType::wrap_under_get_rule(value),
                    )
                };
                Some((key.downcast::<CFString>()?.to_string(), value))
            })
            .collect()
    }

    /// Every certificate in the system roots keychain. Being here does not make one trusted.
    fn system_roots() -> Option<Vec<Vec<u8>>> {
        let keychain = SecKeychain::open(SYSTEM_ROOTS).ok()?;
        ItemSearchOptions::new()
            .keychains(&[keychain])
            .class(ItemClass::certificate())
            .load_data(true)
            .limit(Limit::All)
            .search()
            .ok()?
            .into_iter()
            .map(|item| match item {
                SearchResult::Data(cert) => Some(cert),
                _ => None,
            })
            .collect()
    }

    /// Picks the roots that `list` names. `None` unless it names some, `certs` has them all, and
    /// the list holds nothing beyond roots and refusals.
    pub(super) fn select_roots(list: TrustList, certs: Vec<Vec<u8>>) -> Option<Vec<Vec<u8>>> {
        let mut missing = HashSet::new();
        for (fingerprint, listed) in list {
            match listed {
                Listed::Root => missing.insert(fingerprint),
                Listed::Denied => false,
                Listed::Other => return None,
            };
        }
        if missing.is_empty() {
            return None;
        }
        let selected = certs
            .into_iter()
            .filter(|cert| missing.remove(&fingerprint(cert)))
            .collect();
        missing.is_empty().then_some(selected)
    }

    pub(super) fn fingerprint(cert: &[u8]) -> String {
        use std::fmt::Write as _;
        // Apple's lookup key for a certificate. The keychain it selects from is part of macOS.
        ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, cert)
            .as_ref()
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02X}");
                hex
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    #[test]
    fn simultaneous_first_callers_share_one_load() {
        let (cell, loading) = (OnceLock::new(), Mutex::new(()));
        let loads = AtomicUsize::new(0);
        assert!(load_once(&cell, &loading, || anyhow::bail!("not ready")).is_err());
        let start = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let value = load_once(&cell, &loading, || {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        Ok(loads.fetch_add(1, Ordering::SeqCst) + 1)
                    });
                    assert_eq!(value.unwrap(), 1);
                });
            }
        });
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::macos::*;
    use core_foundation::data::CFData;
    use rustls::pki_types::CertificateDer;
    use std::collections::BTreeSet;

    fn plist(version: &str, entries: &str) -> CFData {
        CFData::from_buffer(
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>trustList</key><dict>{entries}</dict>
<key>trustVersion</key>{version}</dict></plist>"#
            )
            .as_bytes(),
        )
    }

    fn entry(cert: &[u8], extra: &str) -> String {
        format!(
            "<key>{}</key><dict><key>issuerName</key><data>AA==</data><key>modDate</key>\
             <date>2026-01-01T00:00:00Z</date><key>serialNumber</key><data>AA==</data>{extra}</dict>",
            fingerprint(cert)
        )
    }

    #[test]
    fn only_a_complete_and_plain_trust_list_is_used() {
        let certs = || vec![b"one".to_vec(), b"unlisted".to_vec(), b"two".to_vec()];
        let select = |data: CFData| parse_trust_list(&data).and_then(|l| select_roots(l, certs()));
        let (v1, one, two) = ("<integer>1</integer>", entry(b"one", ""), entry(b"two", ""));
        let both = format!("{one}{two}");
        assert_eq!(
            select(plist(v1, &both)),
            Some(vec![b"one".to_vec(), b"two".to_vec()])
        );
        let settings = |inner: &str| format!("<key>trustSettings</key><array>{inner}</array>");
        let result = |number| {
            format!("<dict><key>kSecTrustSettingsResult</key><integer>{number}</integer></dict>")
        };
        let with = |inner: &str| {
            let three = entry(b"three", &settings(inner));
            plist(v1, &format!("{both}{three}"))
        };
        // Up to macOS 15 the system list also names banned authorities it has no certificate for.
        assert_eq!(select(with(&result(3))), select(plist(v1, &both)));
        let banned = format!("{one}{}", entry(b"two", &settings(&result(3))));
        assert_eq!(select(plist(v1, &banned)), Some(vec![b"one".to_vec()]));
        let ssl_only = result(3).replace(
            "<dict>",
            "<dict><key>kSecTrustSettingsPolicyName</key><string>sslServer</string>",
        );
        for (case, data) in [
            ("no entries", plist(v1, "")),
            ("unknown version", plist("<integer>2</integer>", &both)),
            (
                "version of another type",
                plist("<string>1</string>", &both),
            ),
            ("empty settings", with("")),
            ("trusted by a setting", with(&result(1))),
            ("no usable result", with(&result(4))),
            ("refused for one policy", with(&ssl_only)),
            ("two settings", with(&format!("{0}{0}", result(3)))),
            ("settings of another type", with("<true/>")),
            (
                "an unknown field",
                plist(
                    v1,
                    &format!("{one}{}", entry(b"two", "<key>x</key><true/>")),
                ),
            ),
            (
                "a root that is missing",
                plist(v1, &format!("{both}{}", entry(b"three", ""))),
            ),
            (
                "an entry of another type",
                plist(v1, &format!("{both}<key>AA</key><true/>")),
            ),
            (
                "cut off",
                CFData::from_buffer(&plist(v1, &both).bytes()[..300]),
            ),
            ("empty", CFData::from_buffer(b"")),
            (
                "not a dictionary",
                CFData::from_buffer(b"<plist><array/></plist>"),
            ),
        ] {
            assert_eq!(select(data), None, "{case}");
        }
    }

    #[test]
    fn the_user_overrides_the_administrator_who_overrides_the_system() {
        use security_framework::trust_settings::TrustSettingsForCertificate::*;
        let der = |names: &[&str]| -> Vec<Vec<u8>> {
            names.iter().map(|name| name.as_bytes().to_vec()).collect()
        };
        let entry = |name: &str, setting| (name.as_bytes().to_vec(), setting);
        let user = vec![
            entry("user denies", Some(Deny)),
            entry("user denies what admin trusts", Some(Deny)),
            entry("user trusts what admin denies", Some(TrustRoot)),
            entry("user adds", None),
        ];
        let admin = vec![
            entry("user denies what admin trusts", Some(TrustRoot)),
            entry("user trusts what admin denies", Some(Deny)),
            entry("admin denies", Some(Deny)),
            entry("admin adds", Some(TrustAsRoot)),
            entry("no usable setting", Some(Unspecified)),
            entry("invalid setting", Some(Invalid)),
        ];
        let system = der(&[
            "user denies",
            "user trusts what admin denies",
            "admin denies",
            "untouched",
        ]);
        let mut trusted: Vec<_> = merge(user, admin, system)
            .iter()
            .map(|cert| cert.to_vec())
            .collect();
        trusted.sort();
        assert_eq!(
            trusted,
            der(&[
                "admin adds",
                "untouched",
                "user adds",
                "user trusts what admin denies"
            ])
        );
    }

    /// Runs in the process that the next test starts.
    #[test]
    #[ignore]
    fn print_loaded_roots_worker() {
        let loaded = super::load_native_certs();
        println!(
            "loaded {} errors {}",
            loaded.certs.len(),
            loaded.errors.len()
        );
    }

    #[test]
    fn ssl_cert_variables_replace_the_macos_roots() {
        use base64::Engine as _;
        let dir = std::path::PathBuf::from(format!("/tmp/pleb-t-{}-roots", std::process::id()));
        crate::fs_private::ensure_private_dir(&dir).unwrap();
        let file = dir.join("only.pem");
        let body = base64::engine::general_purpose::STANDARD.encode(b"any bytes will do");
        let pem = format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n");
        std::fs::write(&file, pem).unwrap();
        for (name, value, expected) in [
            ("SSL_CERT_FILE", file.clone(), "loaded 1 errors 0"),
            ("SSL_CERT_DIR", dir.clone(), "loaded 1 errors 0"),
            ("SSL_CERT_FILE", dir.join("absent"), "loaded 0 errors 1"),
        ] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["print_loaded_roots_worker", "--ignored", "--nocapture"])
                .env_remove("SSL_CERT_FILE")
                .env_remove("SSL_CERT_DIR")
                .env(name, &value)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains(expected), "{name}={value:?}: {stdout}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Run this on every macOS version and trust setup that matters. A failure to load at all
    /// means that macOS changed, and that pleb is back on the slow path.
    #[test]
    fn this_macs_roots_match_rustls_native_certs() {
        if super::named_by_environment() {
            println!("skipped: SSL_CERT_FILE or SSL_CERT_DIR replaces the macOS roots");
            return;
        }
        let reference = rustls_native_certs::load_native_certs();
        assert!(reference.errors.is_empty(), "{:?}", reference.errors);
        let sorted = |certs: Vec<CertificateDer<'_>>| {
            certs
                .iter()
                .map(|cert| cert.to_vec())
                .collect::<BTreeSet<_>>()
        };
        let (fast, reference) = (sorted(load().expect("fast path")), sorted(reference.certs));
        println!("{} roots", reference.len());
        assert!(
            fast == reference,
            "{} against {}",
            fast.len(),
            reference.len()
        );
    }
}
