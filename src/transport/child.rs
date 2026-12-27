//! Explicit inheritance for transport helpers. Only the daemon resolves
//! renderer configuration, native roots and renderer capacity. A renderer
//! receives its private state path from the caller after this reset.

use std::process::Command;

const COMMON: &[&str] = &[
    "HOME",
    "USER",
    "PATH",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "PLEB_TIMEZONE",
];

#[cfg(target_os = "linux")]
const DISPLAY_ENV: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_DATA_DIRS",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "DBUS_SESSION_BUS_ADDRESS",
];

const DAEMON: &[&str] = &[
    "PLEB_NO_HOME_CEF",
    "PLEB_CEF_RENDERER",
    "PLEB_CEF_MAX_SLOTS",
    "PLEB_NO_KEYCHAIN",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

pub(crate) enum ChildRole {
    Daemon,
    Renderer,
}

impl ChildRole {
    pub(crate) fn configure(&self, command: &mut Command) {
        command.env_clear();
        let mut inherit = |names: &[&str]| {
            for name in names {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        };
        inherit(COMMON);
        #[cfg(target_os = "linux")]
        inherit(DISPLAY_ENV);
        if matches!(self, Self::Daemon) {
            inherit(DAEMON);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_children_receive_only_named_environment_variables() {
        for role in [ChildRole::Daemon, ChildRole::Renderer] {
            let mut command = Command::new("/usr/bin/env");
            command.env("UNRELATED_PRIVATE_INPUT", "synthetic");
            role.configure(&mut command);
            let output = command.output().unwrap();
            assert!(output.status.success());
            for line in String::from_utf8(output.stdout).unwrap().lines() {
                let name = line.split_once('=').unwrap().0;
                #[cfg(target_os = "linux")]
                if DISPLAY_ENV.contains(&name) {
                    continue;
                }
                assert!(
                    COMMON.contains(&name)
                        || matches!(role, ChildRole::Daemon) && DAEMON.contains(&name),
                    "unexpected inherited environment variable {name}"
                );
            }
        }
    }
}
