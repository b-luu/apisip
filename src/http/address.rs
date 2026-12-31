//! The address class of the configured hosts. `init` records whether each
//! host name resolves to a public, private, loopback or link-local address.
//! `run` and `check` resolve it once, refuse a class that changed, and
//! connect only to the addresses they checked. `update` does the same for
//! the host it downloads the spec from.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

use anyhow::{Context, Result, bail};
use url::Host;

use crate::auth::resolve_token_url;
use crate::cmd::printable;
use crate::config::{AddressClass, AuthConfig, Source};

pub fn classify(ip: IpAddr) -> AddressClass {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            // 0.0.0.0/8 reaches the local machine on Linux.
            if v4.is_loopback() || a == 0 {
                AddressClass::Loopback
            } else if v4.is_link_local() {
                AddressClass::LinkLocal
            } else if v4.is_private() || (a == 100 && b & 0xc0 == 64) {
                AddressClass::Private
            } else {
                AddressClass::Public
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return classify(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            // NAT64 (64:ff9b::/96) reaches the IPv4 address in its last 32 bits.
            if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let o = v6.octets();
                return classify(IpAddr::V4(std::net::Ipv4Addr::new(
                    o[12], o[13], o[14], o[15],
                )));
            }
            let first = seg[0];
            if v6.is_loopback() || v6.is_unspecified() {
                AddressClass::Loopback
            } else if first & 0xffc0 == 0xfe80 {
                AddressClass::LinkLocal
            } else if first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfec0 {
                AddressClass::Private
            } else {
                AddressClass::Public
            }
        }
    }
}

/// The host names `source` connects to: the `base_url` host and, for OAuth2,
/// the `token_url` host. IP literals are left out, because their class cannot
/// change, and so are hosts written with `${VAR}`, so that the value from the
/// environment is never written to `apisip.toml`.
fn host_names(source: &Source) -> Result<Vec<String>> {
    Ok(domain_hosts(source)?
        .into_iter()
        .filter(|(_, var)| !var)
        .map(|(h, _)| h)
        .collect())
}

/// Each host name `source` connects to, with whether it is written with
/// `${VAR}`. IP literals are left out, except those from a `${VAR}`, which
/// only `unused` reads, so that it never shows them.
fn domain_hosts(source: &Source) -> Result<Vec<(String, bool)>> {
    let mut urls = vec![(
        source.base_url.as_str(),
        super::parse_base(&source.base_url)?,
    )];
    if let Some(AuthConfig::Oauth2ClientCredentials { token_url, .. }) = &source.auth {
        // Absolute once filled, as `resolve_token_url` decides, so a
        // `${TOKEN_URL}` host counts as written with `${VAR}`.
        // A `token_url` that cannot be filled yet (an unset `${VAR}`) is
        // skipped, so the `base_url` host is still recorded and checked;
        // `ApiClient::build` then fails in `Authenticator::new`, before any
        // connection.
        if let (Ok(filled), Ok(url)) = (
            crate::config::interpolate(token_url),
            resolve_token_url(token_url, &source.base_url),
        ) {
            let raw = if filled.starts_with("http") {
                token_url.as_str()
            } else {
                source.base_url.as_str()
            };
            urls.push((raw, url));
        }
    }
    let mut hosts: Vec<(String, bool)> = Vec::new();
    for (raw, url) in urls {
        let var = authority(raw).contains("${");
        let host = match url.host() {
            Some(Host::Domain(d)) => d.to_string(),
            Some(Host::Ipv4(ip)) if var => ip.to_string(),
            Some(Host::Ipv6(ip)) if var => ip.to_string(),
            _ => continue,
        };
        if !hosts.iter().any(|(h, v)| *h == host && *v == var) {
            hosts.push((host, var));
        }
    }
    Ok(hosts)
}

/// The host name the spec is downloaded from, when `spec` is a URL with one.
fn spec_host(spec: &str) -> Option<String> {
    if !spec.starts_with("http://") && !spec.starts_with("https://") {
        return None;
    }
    match url::Url::parse(spec).ok()?.host()? {
        Host::Domain(d) => Some(d.to_string()),
        _ => None,
    }
}

/// `host_names` plus the spec URL host: every host name whose class
/// `address_class` records.
fn recorded_hosts(source: &Source) -> Result<Vec<String>> {
    let mut hosts = host_names(source)?;
    if let Some(h) = spec_host(&source.spec)
        && !hosts.contains(&h)
    {
        hosts.push(h);
    }
    Ok(hosts)
}

/// A warning for each `address_class` entry that no check reads, with the
/// reason. `hosts` is what `domain_hosts` returns.
fn unused(source: &Source, hosts: &[(String, bool)]) -> Vec<String> {
    let spec = spec_host(&source.spec);
    let mut out = Vec::new();
    for key in source.address_class.keys() {
        let ip = key
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .ok();
        let names = |var: bool| {
            hosts.iter().any(|(h, v)| {
                *v == var && (key.eq_ignore_ascii_case(h) || ip.is_some() && h.parse().ok() == ip)
            })
        };
        if names(false) || spec.as_ref().is_some_and(|h| key.eq_ignore_ascii_case(h)) {
            continue;
        }
        out.push(if names(true) {
            // The key is the value of a `${VAR}`, so it is not shown.
            "warning: an entry of address_class under [source] is never checked: it names \
             a host written with ${VAR} in base_url or token_url, and apisip checks only \
             hosts written out in apisip.toml"
                .to_string()
        } else if ip.is_some() {
            format!(
                "warning: the \"{key}\" entry of address_class under [source] is never \
                 checked: it is an IP address, whose class cannot change"
            )
        } else {
            // The key comes from apisip.toml and may hold a terminal escape.
            let key = printable(key);
            format!(
                "warning: the \"{key}\" entry of address_class under [source] is never \
                 checked: it does not match the base_url, token_url or spec URL host; \
                 fix the host name or remove the entry"
            )
        });
    }
    out
}

/// The `host:port` part of a URL as written, before any `${VAR}` is filled.
/// When the text before the first `://` is not a scheme, that `://` sits in
/// the path or query, or a `${VAR}` supplies the scheme, so the whole URL is
/// returned: any `${VAR}` in it may then supply the host.
fn authority(raw: &str) -> &str {
    match raw.split_once("://") {
        Some((scheme, rest))
            if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
        {
            rest.split(['/', '?', '#']).next().unwrap_or_default()
        }
        _ => raw,
    }
}

#[cfg(test)]
thread_local! {
    /// Answers `lookup` gives on this thread instead of asking the system.
    pub static FAKE_DNS: std::cell::RefCell<BTreeMap<String, Vec<SocketAddr>>> =
        Default::default();
}

fn lookup(host: &str) -> Result<Vec<SocketAddr>> {
    #[cfg(test)]
    if let Some(addrs) = FAKE_DNS.with_borrow(|f| f.get(host).cloned()) {
        return Ok(addrs);
    }
    let addrs: Vec<SocketAddr> = (host, 0)
        .to_socket_addrs()
        .with_context(|| format!("resolving {host}"))?
        .collect();
    if addrs.is_empty() {
        bail!("resolving {host}: no address");
    }
    Ok(addrs)
}

/// The one class all of `addrs` share, or `None` when they differ.
fn class_of(addrs: &[SocketAddr]) -> Option<AddressClass> {
    let first = classify(addrs.first()?.ip());
    addrs
        .iter()
        .all(|a| classify(a.ip()) == first)
        .then_some(first)
}

/// What `init` writes to `address_class`, and a warning for each host that
/// resolves to addresses of several classes. Such a host is left out, as is
/// one that does not resolve.
pub fn record(source: &Source) -> (BTreeMap<String, AddressClass>, Vec<String>) {
    let (mut out, mut warnings) = (BTreeMap::new(), Vec::new());
    for host in recorded_hosts(source).unwrap_or_default() {
        let Ok(addrs) = lookup(&host) else { continue };
        if let Some(class) = class_of(&addrs) {
            out.insert(host, class);
        } else {
            warnings.push(mixed(&host, &addrs));
        }
    }
    (out, warnings)
}

/// Why `init` records no class for `host`, with one address of each class,
/// and how to set the entry by hand.
fn mixed(host: &str, addrs: &[SocketAddr]) -> String {
    let mut seen: Vec<(AddressClass, IpAddr)> = Vec::new();
    for ip in addrs.iter().map(SocketAddr::ip) {
        let class = classify(ip);
        if !seen.iter().any(|(c, _)| *c == class) {
            seen.push((class, ip));
        }
    }
    let found: Vec<String> = seen.iter().map(|(c, ip)| format!("{ip} is {c}")).collect();
    format!(
        "warning: {host} resolves to addresses of several classes ({}), so its address \
         class is not recorded and a DNS change to an internal address goes unnoticed: \
         once it resolves to one class only, add \"{host}\" = \"<class>\" to address_class \
         under [source] in apisip.toml. Until then, an entry makes apisip refuse the host",
        found.join(", ")
    )
}

/// The class `address_class` records for `host`. URL hosts are lowercase,
/// so a key written in another case still matches.
fn recorded(source: &Source, host: &str) -> Option<AddressClass> {
    source
        .address_class
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(host))
        .map(|(_, &c)| c)
}

/// The key of each URL whose host cannot be read, with the reason, which
/// names no value from the environment.
type Unreadable = Vec<(&'static str, String)>;

/// The host names `source` connects to, as `host_names` finds them, but read
/// as written, so an unset `${VAR}` outside the host does not hide a host.
fn hosts_as_written(source: &Source) -> (Vec<String>, Unreadable) {
    let mut urls = vec![("base_url", source.base_url.as_str())];
    if let Some(AuthConfig::Oauth2ClientCredentials { token_url, .. }) = &source.auth {
        urls.push(("token_url", token_url.as_str()));
    }
    let (mut hosts, mut unreadable) = (Vec::<String>::new(), Vec::new());
    for (key, raw) in urls {
        let filled = crate::config::interpolate(raw);
        // A `://` after a `/`, `?` or `#`, as in `?next=http://…`, is no scheme.
        let scheme = raw
            .split_once("://")
            .map(|(scheme, _)| scheme)
            .filter(|s| !s.contains(['/', '?', '#']));
        // A relative `token_url` names the `base_url` host, already counted.
        let relative = key == "token_url"
            && match &filled {
                Ok(f) => !f.starts_with("http"),
                Err(_) => scheme.is_none(),
            };
        if relative {
            continue;
        }
        if authority(raw).contains("${") {
            // A variable in the scheme can hide the host from the checks.
            if scheme.is_some_and(|s| s.contains("${"))
                && let Err(e) = filled
            {
                unreadable.push((key, format!("{e:#}")));
            }
            continue;
        }
        let url = url::Url::parse(raw)
            .or_else(|_| -> Result<url::Url> { Ok(url::Url::parse(&filled?)?) });
        match url {
            Ok(url) => {
                if let Some(Host::Domain(d)) = url.host()
                    && !hosts.iter().any(|h| h == d)
                {
                    hosts.push(d.to_string());
                }
            }
            Err(e) => unreadable.push((key, format!("{e:#}"))),
        }
    }
    if let Some(host) = spec_host(&source.spec)
        && !hosts.contains(&host)
    {
        hosts.push(host);
    }
    (hosts, unreadable)
}

/// Each new host with its class, `None` when it could not be classified.
pub type NewHosts = Vec<(String, Option<AddressClass>)>;

/// The hosts `source` connects to that `before` did not, with no entry in
/// `address_class` yet, each with its class as `record` finds it: `None` when
/// the host does not resolve or resolves to addresses of several classes.
/// Hosts are read as written, and a URL of `source` whose host cannot be read
/// gets a warning that names it.
pub fn new_hosts(source: &Source, before: &Source) -> NewHosts {
    let old = hosts_as_written(before).0;
    let (hosts, unreadable) = hosts_as_written(source);
    for (key, why) in unreadable {
        eprintln!(
            "warning: cannot read the host of {key} in apisip.toml ({why}), so no \
             address class is recorded for it: fix {key}, then add its host to \
             address_class under [source], or re-run `apisip init`"
        );
    }
    hosts
        .into_iter()
        .filter(|h| !old.contains(h) && recorded(source, h).is_none())
        .map(|h| {
            let class = lookup(&h).ok().and_then(|a| class_of(&a));
            (h, class)
        })
        .collect()
}

/// The checked addresses of each recorded host, for the client to connect to.
/// Fails when a host now resolves to an address of another class.
pub fn pinned(source: &Source) -> Result<Vec<(String, Vec<SocketAddr>)>> {
    let hosts = domain_hosts(source)?;
    for warning in unused(source, &hosts) {
        eprintln!("{warning}");
    }
    let mut out = Vec::new();
    for (host, _) in hosts.into_iter().filter(|(_, var)| !var) {
        let Some(want) = recorded(source, &host) else {
            warn_unrecorded(&host);
            continue;
        };
        let addrs = lookup(&host)?;
        check(&host, want, &addrs)?;
        out.push((host, addrs));
    }
    Ok(out)
}

/// The checked addresses of the host `spec` is downloaded from, when
/// `address_class` records it. Fails when it now resolves to another class.
/// An unrecorded host gets a warning, unless `source` does not name it:
/// `update --spec` then records it, as `init` does.
pub fn spec_pins(spec: &str, source: &Source) -> Result<Vec<(String, Vec<SocketAddr>)>> {
    let Some(host) = spec_host(spec) else {
        return Ok(vec![]);
    };
    let Some(want) = recorded(source, &host) else {
        // A host `source` does not name yet is recorded by `update`.
        if recorded_hosts(source).unwrap_or_default().contains(&host) {
            warn_unrecorded(&host);
        }
        return Ok(vec![]);
    };
    let addrs = lookup(&host)?;
    check(&host, want, &addrs)?;
    Ok(vec![(host, addrs)])
}

fn warn_unrecorded(host: &str) {
    eprintln!(
        "warning: apisip.toml records no address class for {host}, so a DNS change \
         to an internal address goes unnoticed: add it to address_class under \
         [source], or re-run `apisip init`"
    );
}

fn check(host: &str, want: AddressClass, addrs: &[SocketAddr]) -> Result<()> {
    if let Some(a) = addrs.iter().find(|a| classify(a.ip()) != want) {
        let got = classify(a.ip());
        bail!(
            "{host} now resolves to {}, a {got} address, but apisip.toml records it as \
             {want}, so apisip does not connect: if the change is intended, change \
             the \"{host}\" entry of address_class under [source] to \"{got}\", \
             keeping the other entries, or re-run `apisip init`",
            a.ip()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_addresses() {
        for (ip, want) in [
            ("8.8.8.8", AddressClass::Public),
            ("100.63.255.255", AddressClass::Public),
            ("100.64.0.1", AddressClass::Private),
            ("100.127.255.255", AddressClass::Private),
            ("100.128.0.0", AddressClass::Public),
            ("10.1.2.3", AddressClass::Private),
            ("172.16.0.1", AddressClass::Private),
            ("192.168.1.1", AddressClass::Private),
            ("127.0.0.1", AddressClass::Loopback),
            ("0.0.0.0", AddressClass::Loopback),
            ("169.254.169.254", AddressClass::LinkLocal),
            ("2606:4700::1111", AddressClass::Public),
            ("::1", AddressClass::Loopback),
            ("::", AddressClass::Loopback),
            ("fe80::1", AddressClass::LinkLocal),
            ("fd00:ec2::254", AddressClass::Private),
            ("fc00::1", AddressClass::Private),
            ("::ffff:169.254.169.254", AddressClass::LinkLocal),
            ("::ffff:8.8.8.8", AddressClass::Public),
            ("64:ff9b::a00:5", AddressClass::Private),
            ("64:ff9b::808:808", AddressClass::Public),
            ("fec0::1", AddressClass::Private),
        ] {
            assert_eq!(classify(ip.parse().unwrap()), want, "{ip}");
        }
    }

    fn source(base_url: &str, token_url: Option<&str>) -> Source {
        let mut c = crate::config::Config::parse(&format!(
            "[source]\nspec='a'\nbase_url='{base_url}'\n[destination]\n"
        ))
        .unwrap();
        c.source.auth = token_url.map(|t| AuthConfig::Oauth2ClientCredentials {
            scheme: None,
            token_url: t.into(),
            client_id: "id".into(),
            client_secret: "secret".into(),
            scopes: vec![],
        });
        c.source
    }

    #[test]
    fn host_names_skip_ip_literals_variables_and_duplicates() {
        unsafe { std::env::set_var("APISIP_ADDR_TEST_HOST", "secret-tenant") };
        let names = |b, t| host_names(&source(b, t)).unwrap();
        assert_eq!(
            names("https://api.example.test/v1", None),
            ["api.example.test"]
        );
        assert_eq!(
            names(
                "https://api.example.test",
                Some("https://auth.example.test/token")
            ),
            ["api.example.test", "auth.example.test"]
        );
        assert_eq!(
            names(
                "https://api.example.test",
                Some("/oauth/token?k=${APISIP_ADDR_TEST_HOST}")
            ),
            ["api.example.test"]
        );
        unsafe { std::env::set_var("APISIP_ADDR_TEST_URL", "https://tenant.example.test/token") };
        assert_eq!(
            names("https://api.example.test", Some("${APISIP_ADDR_TEST_URL}")),
            ["api.example.test"]
        );
        assert!(names("http://127.0.0.1:8080", None).is_empty());
        assert!(names("http://[::1]:8080", Some("http://10.0.0.1/token")).is_empty());
        assert!(names("https://${APISIP_ADDR_TEST_HOST}.example.test", None).is_empty());
        assert!(names("${APISIP_ADDR_TEST_URL}/x?r=http://a.test", None).is_empty());
        assert!(names("${APISIP_ADDR_TEST_URL}?r=http://a.test", None).is_empty());
        assert_eq!(
            names(
                "https://api.example.test",
                Some("${APISIP_ADDR_TEST_URL}?r=http://a.test")
            ),
            ["api.example.test"]
        );
        assert!(names("${APISIP_ADDR_TEST_URL}://a.test", None).is_empty());
        assert_eq!(authority("https://a.test/x"), "a.test");
        assert_eq!(authority("://a.test/${X}"), "://a.test/${X}");
        assert_eq!(authority("1://a.test/${X}"), "1://a.test/${X}");
        assert_eq!(
            names(
                "https://api.example.test",
                Some("https://${APISIP_ADDR_TEST_HOST}.example.test/token")
            ),
            ["api.example.test"]
        );
    }

    #[test]
    fn refuses_an_address_of_another_class() {
        let addrs: Vec<SocketAddr> = vec![
            "93.184.216.34:0".parse().unwrap(),
            "169.254.169.254:0".parse().unwrap(),
        ];
        check("api.example.test", AddressClass::Public, &addrs[..1]).unwrap();
        let err = check("api.example.test", AddressClass::Public, &addrs)
            .unwrap_err()
            .to_string();
        for part in [
            "api.example.test",
            "169.254.169.254",
            "a link-local address",
            "records it as public",
            "the \"api.example.test\" entry of address_class under [source] to \"link-local\"",
        ] {
            assert!(err.contains(part), "{part}: {err}");
        }
        assert_eq!(class_of(&addrs), None);
        assert_eq!(class_of(&addrs[1..]), Some(AddressClass::LinkLocal));
    }

    #[test]
    fn records_and_pins_localhost() {
        let mut s = source("http://localhost:1/v1", None);
        assert_eq!(
            record(&s).0,
            BTreeMap::from([("localhost".to_string(), AddressClass::Loopback)])
        );
        s.address_class = record(&s).0;
        let pins = pinned(&s).unwrap();
        assert_eq!(pins[0].0, "localhost");
        assert!(pins[0].1.iter().all(|a| a.ip().is_loopback()));
        s.address_class
            .insert("localhost".into(), AddressClass::Public);
        assert!(pinned(&s).is_err());
        s.address_class = BTreeMap::from([("LocalHost".to_string(), AddressClass::Public)]);
        assert!(
            pinned(&s).is_err(),
            "a key in another case is still checked"
        );
    }

    #[test]
    fn a_host_of_several_classes_is_explained_and_not_recorded() {
        let addrs = ["93.184.216.34:0", "93.184.216.35:0", "10.0.0.5:0"];
        FAKE_DNS.with_borrow_mut(|f| {
            f.insert(
                "mixed.invalid".into(),
                addrs.map(|a| a.parse().unwrap()).into(),
            );
        });
        let mut s = source("https://mixed.invalid/v1", Some("http://localhost:1/token"));
        let (classes, warnings) = record(&s);
        assert_eq!(
            classes,
            BTreeMap::from([("localhost".to_string(), AddressClass::Loopback)])
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        for part in [
            "mixed.invalid resolves to addresses of several classes",
            "(93.184.216.34 is public, 10.0.0.5 is private)",
            "add \"mixed.invalid\" = \"<class>\" to address_class under [source]",
        ] {
            assert!(warnings[0].contains(part), "{part}: {}", warnings[0]);
        }

        // As the warning says, no entry is accepted while the classes differ.
        for class in [AddressClass::Public, AddressClass::Private] {
            s.address_class = [("mixed.invalid".to_string(), class)].into();
            assert!(pinned(&s).is_err(), "{class}");
        }
    }

    #[test]
    fn warns_about_address_class_entries_never_checked() {
        unsafe { std::env::set_var("APISIP_ADDR_TEST_UNUSED", "tenant.example.test") };
        let mut s = source(
            "https://API.example.test/v1",
            Some("https://${APISIP_ADDR_TEST_UNUSED}/token"),
        );
        for key in [
            "api.example.test",
            "Api.Example.Test",
            "10.0.0.1",
            "[::1]",
            "tenant.example.test",
            "old.example.test",
        ] {
            s.address_class.insert(key.into(), AddressClass::Public);
        }
        let warnings = unused(&s, &domain_hosts(&s).unwrap());
        assert_eq!(warnings.len(), 4, "{warnings:#?}");
        assert!(warnings[0].contains("\"10.0.0.1\" entry") && warnings[0].contains("IP address"));
        assert!(warnings[1].contains("\"[::1]\" entry") && warnings[1].contains("IP address"));
        assert!(
            warnings[2].contains("\"old.example.test\" entry")
                && warnings[2].contains("does not match"),
            "{}",
            warnings[2]
        );
        assert!(
            warnings[3].contains("written with ${VAR}"),
            "{}",
            warnings[3]
        );
        assert!(!warnings[3].contains("tenant"), "{}", warnings[3]);

        unsafe { std::env::set_var("APISIP_ADDR_TEST_IP", "10.9.8.7") };
        let mut s = source("http://${APISIP_ADDR_TEST_IP}:8080", None);
        s.address_class
            .insert("10.9.8.7".into(), AddressClass::Private);
        let warnings = unused(&s, &domain_hosts(&s).unwrap());
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(!warnings[0].contains("10.9.8.7"), "{}", warnings[0]);
        assert!(host_names(&s).unwrap().is_empty());

        unsafe { std::env::set_var("APISIP_ADDR_TEST_IP6", "fd00::7") };
        let mut s = source("http://[${APISIP_ADDR_TEST_IP6}]:8080", None);
        s.address_class
            .insert("[FD00:0::7]".into(), AddressClass::Private);
        let warnings = unused(&s, &domain_hosts(&s).unwrap());
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            !warnings[0].to_lowercase().contains("fd00"),
            "{}",
            warnings[0]
        );

        let mut s = source("https://api.example.test", None);
        s.address_class
            .insert("[api.example.test]".into(), AddressClass::Public);
        let warnings = unused(&s, &domain_hosts(&s).unwrap());
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("does not match"), "{}", warnings[0]);

        let mut s = source("https://api.example.test", None);
        s.address_class
            .insert("old\u{1b}[2J.example.test".into(), AddressClass::Public);
        let warnings = unused(&s, &domain_hosts(&s).unwrap());
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(!warnings[0].contains('\u{1b}'), "{:?}", warnings[0]);
        assert!(
            warnings[0].contains("\"old [2J.example.test\" entry"),
            "{:?}",
            warnings[0]
        );
    }

    #[test]
    fn an_unset_token_url_variable_still_records_the_base_url_host() {
        let s = source(
            "http://localhost:1/v1",
            Some("${APISIP_ADDR_TEST_NEVER_SET}"),
        );
        assert_eq!(
            record(&s).0,
            BTreeMap::from([("localhost".to_string(), AddressClass::Loopback)])
        );
        assert_eq!(host_names(&s).unwrap(), ["localhost"]);
    }

    #[test]
    fn the_spec_host_is_recorded_and_checked_apart_from_run() {
        let mut s = source("http://127.0.0.1:1/v1", None);
        s.spec = "http://localhost:1/openapi.json".into();
        let classes = record(&s).0;
        assert_eq!(
            classes,
            BTreeMap::from([("localhost".to_string(), AddressClass::Loopback)])
        );
        // `run` and `check` do not download the spec, so they do not check its host.
        s.address_class = BTreeMap::from([("localhost".to_string(), AddressClass::Public)]);
        assert!(pinned(&s).unwrap().is_empty());
        let err = spec_pins(&s.spec, &s).unwrap_err().to_string();
        assert!(err.contains("records it as public"), "{err}");
        s.address_class = classes;
        assert_eq!(spec_pins(&s.spec, &s).unwrap()[0].0, "localhost");
        assert!(spec_pins("openapi.json", &s).unwrap().is_empty());
        assert!(
            spec_pins("http://10.0.0.1/openapi.json", &s)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            spec_host("https://API.example.test/openapi.json").as_deref(),
            Some("api.example.test")
        );
        assert_eq!(spec_host("ftp://api.example.test/openapi.json"), None);

        // `update --spec` with a new host records it, as `init` would.
        let before = source("http://127.0.0.1:1/v1", None);
        let mut after = before.clone();
        after.spec = "http://localhost:1/openapi.json".into();
        assert_eq!(
            new_hosts(&after, &before),
            [("localhost".to_string(), Some(AddressClass::Loopback))]
        );
        assert!(new_hosts(&after, &after).is_empty());
    }

    #[test]
    fn update_records_the_spec_host_with_an_unreadable_token_url() {
        let before = source("http://127.0.0.1:1/v1", None);
        let mut after = source("http://127.0.0.1:1/v1", Some("https://[invalid/token"));
        after.spec = "http://localhost:1/openapi.json".into();
        let (_, unreadable) = hosts_as_written(&after);
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].0, "token_url");
        assert_eq!(
            new_hosts(&after, &before),
            [("localhost".to_string(), Some(AddressClass::Loopback))],
            "update must record the spec host despite an unreadable token_url"
        );
    }

    #[test]
    fn a_cross_host_spec_address_class_is_used() {
        let mut s = source("https://api.example.test/v1", None);
        s.spec = "https://spec.example.test/openapi.json".into();
        s.address_class = BTreeMap::from([
            ("api.example.test".into(), AddressClass::Public),
            ("SPEC.example.test".into(), AddressClass::Public),
        ]);
        let warnings = unused(&s, &domain_hosts(&s).unwrap());
        assert!(
            warnings.is_empty(),
            "unexpected address_class warnings: {warnings:?}"
        );
    }

    #[test]
    fn hosts_are_read_as_written_and_an_unreadable_url_is_named() {
        let unset = "APISIP_ADDR_TEST_NEVER_SET";
        let read = |b: &str, t: Option<&str>| {
            let b = b.replace("UNSET", unset);
            let t = t.map(|t| t.replace("UNSET", unset));
            hosts_as_written(&source(&b, t.as_deref()))
        };
        assert_eq!(
            read(
                "https://api.example.test/${UNSET}",
                Some("https://auth.example.test/token?k=${UNSET}")
            ),
            (
                vec!["api.example.test".to_string(), "auth.example.test".into()],
                vec![]
            )
        );
        // Relative, or written with a variable: nothing to read.
        assert_eq!(
            read("https://api.example.test", Some("/oauth/${UNSET}")),
            (vec!["api.example.test".to_string()], vec![])
        );
        assert_eq!(
            read("https://api.example.test", Some("/oauth/token")),
            (vec!["api.example.test".to_string()], vec![])
        );
        for t in [
            "/oauth/${UNSET}?next=http://a.test",
            "${UNSET}?next=http://a.test",
            "${UNSET}#http://a.test",
        ] {
            assert_eq!(
                read("https://api.example.test", Some(t)),
                (vec!["api.example.test".to_string()], vec![]),
                "{t}"
            );
        }
        assert!(read("https://${UNSET}/v1", Some("${UNSET}")).0.is_empty());
        let (hosts, unreadable) = read(
            "${UNSET}://api.example.test/v1",
            Some("https://auth.example.test/token"),
        );
        assert_eq!(hosts, ["auth.example.test"]);
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].0, "base_url");
        assert!(unreadable[0].1.contains(unset), "{unreadable:?}");
        let (hosts, unreadable) = read(
            "https://api.example.test/${UNSET}",
            Some("${UNSET}://auth.example.test/token"),
        );
        assert_eq!(
            (hosts, unreadable[0].0),
            (vec!["api.example.test".to_string()], "token_url")
        );
        // One entry for a host both URLs name.
        assert_eq!(
            read(
                "https://api.example.test/${UNSET}",
                Some("https://API.example.test/token")
            )
            .0,
            ["api.example.test"]
        );
    }
}
