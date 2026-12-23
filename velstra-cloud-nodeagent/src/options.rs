//! What a hypervisor is told.
//!
//! Both hypervisors take most of what describes a guest as one text: a list of
//! `key=value` with commas between. A value that comes from outside the function
//! that writes the argument goes through one of the two lists here, and never
//! through `format!`, whatever was checked before it got this far.
//!
//! The two are not the same language. QEMU reads a doubled comma as one that
//! belongs to the value, so anything can be said. Cloud Hypervisor has quotes
//! and brackets instead, with rules that changed between releases; what would
//! need them is refused.

use std::{ffi::OsString, fmt::Display, path::Path};

use crate::host::{HostError, Result};

/// A value inside a QEMU option list.
pub fn quoted_for_qemu(value: &str) -> String {
    value.replace(',', ",,")
}

/// The path of a file or device this node hands to a hypervisor.
///
/// Absolute and without `..`, as every path is that this node makes below one of
/// its directories.
pub fn checked_path(path: &Path) -> Result<&str> {
    let is_plain = path.is_absolute()
        && !path
            .components()
            .any(|part| part == std::path::Component::ParentDir);
    match path.to_str() {
        Some(text) if is_plain && !text.contains(char::is_control) => Ok(text),
        _ => Err(HostError::failed(format!(
            "{path:?} is not a path a guest can be given: it has to be absolute, without `..` \
             and without control characters"
        ))),
    }
}

/// Where a guest is sent or received: a socket on this machine, or a host and
/// a port.
///
/// A receiver of this platform names one of these two and nothing else.
pub fn checked_transfer_url(url: &str) -> Result<&str> {
    let is_known = if let Some(path) = url.strip_prefix("unix:") {
        checked_path(Path::new(path)).is_ok()
    } else if let Some((host, port)) = url
        .strip_prefix("tcp:")
        .and_then(|rest| rest.rsplit_once(':'))
    {
        let bare = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .filter(|inner| inner.contains(':'))
            .unwrap_or(host);
        let is_named = |c: char| c.is_ascii_alphanumeric() || "-._:%".contains(c);
        !bare.is_empty()
            && !bare.starts_with('-')
            && bare.chars().all(is_named)
            && (bare != host || !host.contains(':'))
            && port.parse::<u16>().is_ok()
    } else {
        false
    };
    if is_known {
        return Ok(url);
    }
    Err(HostError::failed(format!(
        "{url:?} is not where a guest can be sent: it has to be tcp:<host>:<port> or \
         unix:<absolute path>"
    )))
}

/// How a hypervisor reads the values in a list.
#[derive(Clone, Copy)]
enum Syntax {
    Qemu,
    CloudHypervisor,
}

/// One argument that is a list of settings.
///
/// The first value that cannot be said is remembered, and [`Self::done`]
/// answers with it, so that a list reads like the argument it becomes.
#[must_use]
pub struct Options {
    syntax: Syntax,
    text: Result<String>,
}

impl Options {
    /// A list for QEMU, after what it begins with: `virtio-net-pci`, `tap`, or
    /// nothing.
    pub fn qemu(kind: &'static str) -> Self {
        Self {
            syntax: Syntax::Qemu,
            text: Ok(kind.to_string()),
        }
    }

    /// A list for QEMU that begins with a socket, as `-qmp` and `-vnc` do.
    pub fn qemu_socket(path: &Path) -> Self {
        Self {
            syntax: Syntax::Qemu,
            text: checked_path(path).map(|path| format!("unix:{}", quoted_for_qemu(path))),
        }
    }

    pub fn cloud_hypervisor() -> Self {
        Self {
            syntax: Syntax::CloudHypervisor,
            text: Ok(String::new()),
        }
    }

    pub fn set(self, key: &str, value: impl Display) -> Self {
        let value = value.to_string();
        let said = self.syntax.say(key, &value);
        self.and(said)
    }

    pub fn path(self, key: &str, path: &Path) -> Self {
        let said = checked_path(path).and_then(|path| self.syntax.say(key, path));
        self.and(said)
    }

    /// Where a guest is sent to or received at. Its brackets are an IPv6
    /// address and always a pair, which is what Cloud Hypervisor asks of them.
    pub fn transfer_url(self, key: &str, url: &str) -> Self {
        let said = checked_transfer_url(url).and_then(|url| match self.syntax {
            Syntax::CloudHypervisor if !url.starts_with("unix:") => Ok(format!("{key}={url}")),
            _ => self.syntax.say(key, url),
        });
        self.and(said)
    }

    /// Settings that are a list of this syntax already.
    pub fn list(self, settings: Result<String>) -> Self {
        self.and(settings)
    }

    fn and(self, said: Result<String>) -> Self {
        let text = self.text.and_then(|before| {
            said.map(|said| {
                if before.is_empty() {
                    said
                } else {
                    format!("{before},{said}")
                }
            })
        });
        Self { text, ..self }
    }

    pub fn text(self) -> Result<String> {
        self.text
    }

    pub fn done(self) -> Result<OsString> {
        self.text.map(OsString::from)
    }
}

impl Syntax {
    fn say(self, key: &str, value: &str) -> Result<String> {
        let refused = |why: &str| {
            Err(HostError::failed(format!(
                "{value:?} cannot be given to a guest as its {key}: {why}"
            )))
        };
        if value.contains(char::is_control) {
            return refused("it has a control character in it");
        }
        match self {
            Self::Qemu => Ok(format!("{key}={}", quoted_for_qemu(value))),
            Self::CloudHypervisor if value.contains([',', '"', '[', ']']) => {
                refused("Cloud Hypervisor gives commas, quotes and brackets a meaning of their own")
            }
            Self::CloudHypervisor if value.trim() != value => {
                refused("Cloud Hypervisor drops the blanks around it")
            }
            Self::CloudHypervisor => Ok(format!("{key}={value}")),
        }
    }
}

/// Every field of a guest that comes from another part of the platform, each with
/// a value that has to be quoted.
#[cfg(test)]
pub(crate) fn unusual_requests(
    usual: &crate::host::VmRequest,
) -> Vec<(String, crate::host::VmRequest)> {
    type Put = fn(&mut crate::host::VmRequest, String);
    let fields: [(&str, Put); 7] = [
        ("instance", |r, v| r.instance = v),
        ("boot_disk", |r, v| {
            r.boot_disk = Some(format!("/dev/vg/{v}"))
        }),
        ("boot_disk", |r, v| r.boot_disk = Some(v)),
        ("boot_volume", |r, v| r.boot_volume = Some(v)),
        ("tap", |r, v| r.nics[0].tap = v),
        ("mac", |r, v| r.nics[0].mac = Some(v)),
        ("devices", |r, v| r.devices[0] = v),
    ];
    let values = [
        "a,b=c",
        ",b=c",
        "a=b",
        "a\nb",
        "-b",
        "..",
        "../b",
        "\"a,b=c\"",
        "[a,b]",
    ];
    fields
        .iter()
        .flat_map(|(field, put)| {
            values.iter().map(move |value| {
                let mut request = usual.clone();
                put(&mut request, value.to_string());
                (format!("{field} {value:?}"), request)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As QEMU's own parser takes a list apart: a comma ends a value, two are
    /// one that belongs to it.
    fn as_qemu_reads(list: &str) -> Vec<String> {
        let marked = list.replace(",,", "\u{1}");
        marked
            .split(',')
            .map(|part| part.replace('\u{1}', ","))
            .collect()
    }

    #[test]
    fn a_value_stays_one_value_or_is_refused() {
        // Value, whether QEMU can be told it, whether Cloud Hypervisor can.
        let cases = [
            ("plain", true, true),
            ("a,b=c", true, false),
            (",,", true, false),
            ("a=b", true, true),
            ("-device", true, true),
            ("..", true, true),
            ("a\nb", false, false),
            ("a\0b", false, false),
            ("\"a", true, false),
            ("[a", true, false),
            (" a", true, false),
        ];
        for (value, for_qemu, for_ch) in cases {
            let qemu = Options::qemu("dev").set("k", value).set("last", 1).text();
            assert_eq!(qemu.is_ok(), for_qemu, "{value:?}");
            if let Ok(list) = qemu {
                let expected = ["dev".to_string(), format!("k={value}"), "last=1".into()];
                assert_eq!(as_qemu_reads(&list), expected);
            }
            let ch = Options::cloud_hypervisor()
                .set("k", value)
                .set("last", 1)
                .text();
            assert_eq!(ch.is_ok(), for_ch, "{value:?}");
            if let Ok(list) = ch {
                assert_eq!(list, format!("k={value},last=1"));
            }
        }
    }

    #[test]
    fn a_path_is_absolute_and_goes_nowhere_else() {
        for good in ["/a/b", "/a=b", "/a/..b", "/a/-b", "/a,b"] {
            assert!(checked_path(Path::new(good)).is_ok(), "{good}");
        }
        for bad in [
            "", "a", "-a", "nbd:host", "json:{}", "/a/../b", "/..", "/a\nb",
        ] {
            assert!(checked_path(Path::new(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_guest_is_sent_to_a_host_or_a_socket_and_nothing_else() {
        for good in [
            "tcp:10.0.0.2:49152",
            "tcp:node-b.example:49152",
            "tcp:[fd00::2]:49152",
            "unix:/run/velstra-guests/a/migrate.sock",
        ] {
            assert!(checked_transfer_url(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "exec:true",
            "file:/a",
            "fd:3",
            "tcp:host",
            "tcp::1",
            "tcp:-h:1",
            "tcp:h:1,multifd=on",
            "tcp:h,k=v:1",
            "tcp:h:99999",
            "tcp:[h:1",
            "tcp:fd00::2:1",
            "unix:relative",
            "unix:/a/../b",
            "unix:/a\nb",
        ] {
            assert!(checked_transfer_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_first_thing_that_cannot_be_said_is_the_answer() {
        let why = Options::qemu("dev")
            .set("first", "a\nb")
            .path("second", Path::new("relative"))
            .done()
            .unwrap_err()
            .to_string();
        assert!(why.contains("first"), "{why}");
    }
}
