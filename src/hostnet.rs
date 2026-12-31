//! How this computer reaches the internet, handed to its Linux and Windows VMs: the proxy its programs are told
//! to use, and the certificates its owner made it trust. A cloud machine often has the internet
//! only through such a proxy, which signs what it lets through with a certificate of its own.
//! QEMU's network lets a VM's connections out as this computer's, so without these a VM there gets
//! refused connections and certificate errors.
//!
//! None of it belongs in an image: images are shared, and the proxy's port can change with each
//! session. So it is given to a VM at each start, and to a build's VM only while it works.

use std::path::Path;

use crate::instance::Os;
use crate::log;

/// The guest's name for this computer in QEMU's network.
const HOST_IN_GUEST: &str = "10.0.2.2";

/// Turns this off (`0`), or allows handing over a proxy whose address has a password in it (`1`).
const SWITCH: &str = "AGENTPC_GUEST_PROXY";

/// Where the computer's owner puts certificates to trust: Debian and Ubuntu, Fedora and Red Hat,
/// openSUSE, Arch.
const ANCHORS: [&str; 4] = [
    "/usr/local/share/ca-certificates",
    "/etc/pki/ca-trust/source/anchors",
    "/etc/pki/trust/anchors",
    "/etc/ca-certificates/trust-source/anchors",
];

/// The most that fits in one SSH command with the rest of it, before base64.
const LIMIT: usize = 60_000;

/// The same for Windows, where a command line has at most 32,767 characters.
const WINDOWS_LIMIT: usize = 12_000;

const APPLY: &str = include_str!("../guests/helpers/agentpc-host-network");
const WINDOWS_APPLY: &str = include_str!("../guests/windows/host-network.ps1");

#[derive(Debug, Default, PartialEq, Eq)]
struct HostNet {
    /// `https_proxy=http://10.0.2.2:3128` and the like.
    env: Vec<String>,
    /// PEM certificates.
    certificates: Vec<String>,
}

impl HostNet {
    fn read() -> Self {
        let switch = std::env::var(SWITCH).unwrap_or_default();
        if crate::host::MACOS || switch == "0" {
            return Self::default();
        }
        let env = proxies(|name| std::env::var(name).ok(), switch == "1");
        let mut certificates = vec![];
        for dir in ANCHORS {
            collect_certificates(Path::new(dir), 3, &mut certificates);
        }
        if certificates.iter().map(String::len).sum::<usize>() > LIMIT {
            log!("this computer trusts too many certificates of its own to give them to VMs");
            certificates.clear();
        }
        Self { env, certificates }
    }

    /// The settings as `agentpc-host-network` reads them.
    fn text(&self) -> String {
        let mut s = String::new();
        for line in &self.env {
            s += line;
            s.push('\n');
        }
        for c in &self.certificates {
            s += c;
        }
        s
    }
}

/// The proxy settings among the variables `get` knows, for a guest: a proxy on this computer
/// itself is at `HOST_IN_GUEST` there.
fn proxies(get: impl Fn(&str) -> Option<String>, with_passwords: bool) -> Vec<String> {
    let either = |name: &str| {
        get(name)
            .or_else(|| get(&name.to_uppercase()))
            .filter(|v| !v.is_empty())
    };
    let mut env = vec![];
    for name in ["http_proxy", "https_proxy"] {
        let Some(url) = either(name).and_then(|v| for_guest(&v)) else {
            continue;
        };
        if url.contains('@') && !with_passwords {
            log!("{name} has a password in it, so VMs don't get it; {SWITCH}=1 allows that");
            continue;
        }
        env.push(format!("{name}={url}"));
    }
    if !env.is_empty() {
        let mut not = either("no_proxy").filter(|v| plain(v)).unwrap_or_default();
        if !not.is_empty() {
            not.push(',');
        }
        not += "localhost,127.0.0.1,::1,";
        not += HOST_IN_GUEST;
        env.push(format!("no_proxy={not}"));
    }
    env
}

/// A proxy's address as a guest reaches it. None if it isn't a usable one.
fn for_guest(url: &str) -> Option<String> {
    let url = url.trim();
    if !plain(url) {
        return None;
    }
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let rest = rest.trim_end_matches('/');
    let (login, address) = rest
        .rsplit_once('@')
        .map_or(("", rest), |(login, a)| (login, a));
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, format!(":{port}"))
        }
        _ => (address, String::new()),
    };
    if host.is_empty() {
        return None;
    }
    let local = host == "localhost" || host == "[::1]" || host.starts_with("127.");
    let host = if local { HOST_IN_GUEST } else { host };
    let at = if login.is_empty() { "" } else { "@" };
    Some(format!("{scheme}://{login}{at}{host}{port}"))
}

/// Whether `v` can go into the guest's settings files as it is.
fn plain(v: &str) -> bool {
    v.bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b'\\' | b'`' | b'$' | b';'))
}

/// The certificates in the files under `dir`, `depth` folders deep, each once and in a fixed order.
fn collect_certificates(dir: &Path, depth: u8, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            if depth > 1 {
                collect_certificates(&path, depth - 1, found);
            }
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            for c in certificates_in(&text) {
                if !found.contains(&c) {
                    found.push(c);
                }
            }
        }
    }
}

/// The PEM certificates in `text`, without what is around them.
fn certificates_in(text: &str) -> Vec<String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut found = vec![];
    let mut rest = text;
    while let Some((_, after)) = rest.split_once(BEGIN) {
        let Some((body, after)) = after.split_once(END) else {
            break;
        };
        let body: String = body.split_whitespace().collect();
        if !body.is_empty()
            && body
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        {
            let mut pem = format!("{BEGIN}\n");
            for line in body.as_bytes().chunks(64) {
                pem += &String::from_utf8_lossy(line);
                pem.push('\n');
            }
            found.push(pem + END + "\n");
        }
        rest = after;
    }
    found
}

/// The shell command, for a user with sudo, that gives a Linux guest this computer's settings, and
/// takes back what an earlier start gave it and no longer holds.
pub fn command() -> String {
    command_for(&HostNet::read())
}

/// It reads the script from its input: sudo logs a command's arguments, and the settings must not
/// stay in a log on the disk of an image.
fn command_for(net: &HostNet) -> String {
    let settings = net.text();
    let script = format!("set -- '{}'\n{APPLY}", base64(&settings));
    let run = format!("echo {} | base64 -d | sudo sh", base64(&script));
    if settings.is_empty() {
        // The usual case, which must not cost a start anything.
        return format!("if [ -e /etc/agentpc-host-network ]; then {run}; fi");
    }
    run
}

/// The same for the first boot of a build's VM, to run before it downloads anything. None if there is
/// nothing to give.
pub fn first_boot() -> Option<String> {
    let net = HostNet::read();
    (net != HostNet::default()).then(|| command_for(&net))
}

/// The PowerShell, for an administrator, that does what `command` does in a Windows guest.
pub fn windows_command() -> String {
    windows_command_for(HostNet::read())
}

fn windows_command_for(mut net: HostNet) -> String {
    if net.certificates.iter().map(String::len).sum::<usize>() > WINDOWS_LIMIT {
        log!("this computer trusts too many certificates of its own to give them to Windows VMs");
        net.certificates.clear();
    }
    let settings = net.text();
    let run = format!("& {{\n{WINDOWS_APPLY}\n}} '{}'", base64(&settings));
    if settings.is_empty() {
        return format!(
            "if (Test-Path \"$env:ProgramData\\agentpc\\host-network.txt\") {{ {run} }}"
        );
    }
    run
}

/// The same as a script file for a Windows build's first logon, which downloads some of the setup.
/// None if there is nothing to give.
pub fn windows_first_logon() -> Option<String> {
    let net = HostNet::read();
    (net != HostNet::default()).then(|| windows_command_for(net))
}

/// The Arch build script, with the settings its VM has given to the system it installs too, for as
/// long as it works in there.
pub fn in_arch_build(script: &str) -> anyhow::Result<String> {
    const INSIDE: &str = "\narch-chroot \"$root\" /root/setup.sh\n";
    anyhow::ensure!(script.contains(INSIDE), "the Arch build has no {INSIDE:?}");
    let network = format!(
        "arch-chroot \"$root\" sh -c \"$(echo {} | base64 -d)\" agentpc-host-network",
        base64(APPLY)
    );
    Ok(script.replacen(
        INSIDE,
        &format!(
            "\nif [ -e /etc/agentpc-host-network ]; then\n    \
             {network} \"$(base64 -w 0 /etc/agentpc-host-network)\"\nfi\
             {INSIDE}{network} ''\n"
        ),
        1,
    ))
}

fn base64(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// Give a build's VM the settings while it works.
pub fn lend(inst: &crate::instance::Instance) -> anyhow::Result<()> {
    if inst.os == Os::Windows {
        return run(inst, &crate::ops::windows_command(&windows_command()));
    }
    run(inst, &command())
}

/// Take them back, before its disk becomes an image. A deleted file's data stays on the disk until
/// fstrim drops it (Windows does so by itself). A container's is run for it (`container`), which it may not do itself.
pub fn take_back(inst: &crate::instance::Instance) -> anyhow::Result<()> {
    if inst.os == Os::Windows {
        let command = windows_command_for(HostNet::default());
        return run(inst, &crate::ops::windows_command(&command));
    }
    let command = command_for(&HostNet::default());
    run(
        inst,
        &command.replace(
            "| sudo sh;",
            "| sudo sh && sync && { [ -d /run/agentpc ] || sudo fstrim /; };",
        ),
    )
}

fn run(inst: &crate::instance::Instance, command: &str) -> anyhow::Result<()> {
    if !inst.os.is_linux() && inst.os != Os::Windows {
        return Ok(());
    }
    let out = crate::ops::ssh(inst, command)?;
    anyhow::ensure!(
        out.status.success(),
        "{}: setting up its network failed: {}",
        inst.name,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(vars: &[(&str, &str)], with_passwords: bool) -> Vec<String> {
        proxies(
            |name| {
                let found = vars.iter().find(|(n, _)| *n == name);
                found.map(|(_, v)| v.to_string())
            },
            with_passwords,
        )
    }

    #[test]
    fn a_proxy_on_this_computer_is_at_its_guest_address() {
        for (url, guest) in [
            ("http://127.0.0.1:38391", "http://10.0.2.2:38391"),
            ("http://localhost:3128/", "http://10.0.2.2:3128"),
            ("http://[::1]:3128", "http://10.0.2.2:3128"),
            ("127.0.0.1:8080", "http://10.0.2.2:8080"),
            ("http://proxy.corp:3128", "http://proxy.corp:3128"),
            ("socks5h://127.0.0.1:1080", "socks5h://10.0.2.2:1080"),
            ("http://a@localhost:1", "http://a@10.0.2.2:1"),
            ("http://proxy.corp", "http://proxy.corp"),
        ] {
            assert_eq!(for_guest(url).as_deref(), Some(guest), "{url}");
        }
        for bad in [
            "",
            "http://",
            "http://a\nb:1",
            "http://a$(id):1",
            "http://\"a:1",
        ] {
            assert_eq!(for_guest(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn guests_get_the_proxies_programs_here_use() {
        assert!(given(&[("no_proxy", "x")], false).is_empty());
        assert_eq!(
            given(
                &[("HTTPS_PROXY", "http://localhost:1"), ("no_proxy", ".corp")],
                false
            ),
            [
                "https_proxy=http://10.0.2.2:1",
                "no_proxy=.corp,localhost,127.0.0.1,::1,10.0.2.2"
            ]
        );
        // A login is only handed to a VM, and what runs in it, when asked to.
        let login = [("https_proxy", "http://a@proxy:1")];
        assert!(given(&login, false).is_empty());
        assert_eq!(given(&login, true)[0], "https_proxy=http://a@proxy:1");
    }

    #[test]
    fn only_certificates_are_taken_from_a_file() {
        let pem = |body: &str| {
            format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n")
        };
        let text = format!(
            "# Corp root\n{}junk\n-----BEGIN X509 CRL-----\nRw==\n-----END X509 CRL-----\n\
             {}{}-----BEGIN CERTIFICATE-----\ncut",
            pem("QUJD\r\nREVG\r"),
            pem("$(id)"),
            pem("Rw==")
        );
        assert_eq!(certificates_in(&text), [pem("QUJDREVG"), pem("Rw==")]);
    }

    #[test]
    fn an_arch_build_gives_them_to_what_it_installs() {
        let script = include_str!("../guests/arch/build.sh");
        let edited = in_arch_build(script).unwrap();
        let at = |what: &str| edited.find(what).unwrap();
        let inside = at("\"$root\" /root/setup.sh");
        assert!(at("base64 -w 0 /etc/agentpc-host-network") < inside);
        let back = at("agentpc-host-network ''\n");
        assert!(inside < back && back < at("umount -R"));
        assert!(in_arch_build("true").is_err());
    }

    #[test]
    fn a_guest_without_settings_costs_a_start_nothing() {
        let none = command_for(&HostNet::default());
        assert!(none.starts_with("if [ -e /etc/agentpc-host-network ]"));
        let some = command_for(&HostNet {
            env: vec!["https_proxy=http://10.0.2.2:1".into()],
            certificates: vec![],
        });
        // Nothing of it in what sudo logs.
        assert!(some.ends_with(" | base64 -d | sudo sh"), "{some}");
        assert!(!some.contains(['\n', '\'']));
    }
}
