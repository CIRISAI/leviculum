//! +ciris (leviculum#101): finding a UPnP router, and reading what it sends.
//!
//! The calls to the router are `igd-next`'s. The search is not: any device on
//! the network can answer one, and `igd-next` reads the answer with a parser
//! that writes out entities of the sender's own as often as they are named. A
//! description of 1 MB stood for 89 GB, on the node's only thread. Here nothing
//! costs more than its length, and devices are asked side by side, so one that
//! is slow does not hide the router. `igd-next` reads only what
//! [`Element::write`] wrote.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use http_body_util::{BodyExt, Empty, Limited};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use igd_next::aio::tokio::Tokio;
use igd_next::aio::{Gateway, Provider};
use igd_next::RequestError;
use tokio::net::UdpSocket;
use url::{Host, Url};

/// What is searched for. A router answers to at least one of them.
const TARGETS: [&str; 3] = [
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];

/// The services that map ports.
const SERVICES: [&str; 3] = [
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANIPConnection:2",
];

/// The largest description read. A router's have some 20 KB.
const DESCRIPTION_MAX: usize = 256 * 1024;
/// The largest answer to a call that is read. They have less than 2 KB.
const ANSWER_MAX: usize = 64 * 1024;
/// How deep elements may stand in each other.
const DEPTH_MAX: usize = 64;
/// How many descriptions are read in one search, and how many of one device.
const DESCRIPTIONS_MAX: usize = 32;
const DESCRIPTIONS_OF_ONE: usize = 4;

/// A router that maps ports.
pub(crate) type Router = Gateway<Rewritten>;

/// `igd-next`'s way to the router, with each answer read and written anew
/// before `igd-next` sees it.
#[derive(Clone, Debug)]
pub(crate) struct Rewritten;

impl Provider for Rewritten {
    async fn send_async(url: &str, action: &str, body: &str) -> Result<String, RequestError> {
        let answer = Tokio::send_async(url, action, body).await?;
        let read = (answer.len() <= ANSWER_MAX).then(|| Element::read(answer.as_bytes()));
        let Some(read) = read.flatten() else {
            return Err(RequestError::InvalidResponse(String::new()));
        };
        let mut written = String::new();
        read.write(&mut written);
        Ok(written)
    }
}

/// Ask the network of `local` for a router that maps ports, `ssdp` being the
/// group such devices listen on. `None` when none has answered in time. A
/// device is asked at its own address only, or at a `trusted` one.
pub(crate) async fn search(
    local: Ipv4Addr,
    ssdp: SocketAddr,
    trusted: &[IpAddr],
    within: Duration,
) -> io::Result<Option<Router>> {
    let socket = UdpSocket::bind((local, 0)).await?;
    let mut asked = Err(io::ErrorKind::Other.into());
    for target in TARGETS {
        let ask = format!(
            "M-SEARCH * HTTP/1.1\r\nHost:{ssdp}\r\nST:{target}\r\n\
             Man:\"ssdp:discover\"\r\nMX:3\r\n\r\n"
        );
        let sent = socket.send_to(ask.as_bytes(), ssdp).await;
        asked = asked.or(sent);
    }
    asked?;
    let found = async {
        let mut packet = [0; 1500];
        let mut tried: Vec<Url> = Vec::new();
        let mut trying = FuturesUnordered::new();
        loop {
            let answer = tokio::select! {
                Some(router) = trying.next() => match router {
                    Some(router) => return router,
                    None => continue,
                },
                answer = socket.recv_from(&mut packet) => answer,
            };
            let Ok((len, from)) = answer else {
                // Of an earlier packet. Others may still answer.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let Some(location) = location(&packet[..len], from.ip(), trusted) else {
                continue;
            };
            let of_it = tried.iter().filter(|t| t.host() == location.host());
            if of_it.count() < DESCRIPTIONS_OF_ONE
                && tried.len() < DESCRIPTIONS_MAX
                && !tried.contains(&location)
            {
                tried.push(location.clone());
                trying.push(router_at(location, from.ip(), trusted));
            }
        }
    };
    Ok(tokio::time::timeout(within, found).await.ok())
}

/// Where an answer to the search says the device is described.
fn location(answer: &[u8], from: IpAddr, trusted: &[IpAddr]) -> Option<Url> {
    let text = std::str::from_utf8(answer).ok()?;
    let location = text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("location")
            .then(|| value.trim())
    })?;
    let location = Url::parse(location).ok()?;
    place(&location, from, trusted).map(|_| location)
}

/// The address `url` is at, if it is plain HTTP and at the address the device
/// answered `from`, or a `trusted` one.
fn place(url: &Url, from: IpAddr, trusted: &[IpAddr]) -> Option<SocketAddr> {
    let Some(Host::Ipv4(ip)) = url.host() else {
        return None;
    };
    let ip = IpAddr::V4(ip);
    let its_own = ip == from && !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast();
    let bare = url.scheme() == "http" && url.username().is_empty() && url.password().is_none();
    let port = url.port_or_known_default().filter(|port| *port != 0)?;
    (bare && (its_own || trusted.contains(&ip))).then(|| SocketAddr::new(ip, port))
}

/// The router described at `location`, if it is one.
async fn router_at(location: Url, from: IpAddr, trusted: &[IpAddr]) -> Option<Router> {
    let found = async {
        let root = Element::read(&get(&location).await?)?;
        let base = match root.says("URLBase") {
            Some(base) => location.join(base).ok()?,
            None => location.clone(),
        };
        let (service, description, control) = root.all("device").find_map(port_service)?;
        let at = |url: &str| {
            let url = base.join(url).ok()?;
            place(&url, from, trusted).map(|_| url)
        };
        let (description, control) = (at(description)?, at(control)?);
        let control_schema = actions(&Element::read(&get(&description).await?)?);
        Some(Gateway {
            addr: place(&location, from, trusted)?,
            root_url: location.path().to_string(),
            control_url: control.into(),
            control_schema_url: description.into(),
            control_schema,
            service_type: service.to_string(),
            ipv6_firewall_control_url: None,
            provider: Rewritten,
        })
    }
    .await;
    if found.is_none() {
        tracing::debug!("port mapping: {location} is no UPnP router that maps ports");
    }
    found
}

/// What `url` holds.
async fn get(url: &Url) -> Option<Vec<u8>> {
    let client = Client::builder(TokioExecutor::new()).build_http::<Empty<&'static [u8]>>();
    let answer = client.get(url.as_str().parse().ok()?).await.ok()?;
    let body = Limited::new(answer.into_body(), DESCRIPTION_MAX);
    Some(body.collect().await.ok()?.to_bytes().into())
}

/// The service of `device` or of one inside it that maps ports: its name,
/// where it is described, and where it is called.
fn port_service(device: &Element) -> Option<(&str, &str, &str)> {
    let mut services = device.all("serviceList").flat_map(|l| l.all("service"));
    let its_own = services.find_map(|service| {
        let name = service.says("serviceType")?;
        let known = SERVICES.contains(&name);
        known.then_some((name, service.says("SCPDURL")?, service.says("controlURL")?))
    });
    let mut inside = device.all("deviceList").flat_map(|l| l.all("device"));
    its_own.or_else(|| inside.find_map(port_service))
}

/// What each action of a service takes, by name.
fn actions(service: &Element) -> HashMap<String, Vec<String>> {
    let actions = service.all("actionList").flat_map(|l| l.all("action"));
    let takes = actions.filter_map(|action| {
        let arguments = action.child("argumentList")?.all("argument");
        let taken = arguments.filter(|a| a.says("direction") == Some("in"));
        let names = taken.filter_map(|a| a.says("name")).map(str::to_string);
        Some((action.says("name")?.to_string(), names.collect()))
    });
    takes.collect()
}

/// An element of XML: its name without the namespace, the text directly in it
/// and the elements in it.
#[derive(Debug, Default, PartialEq)]
struct Element {
    name: String,
    text: String,
    children: Vec<Element>,
}

impl Element {
    /// The outermost element of `xml`. `None` with a document type, where a
    /// sender would name entities of its own: no device needs one.
    fn read(xml: &[u8]) -> Option<Self> {
        // Some routers write their own name in Latin-1. What is looked for is
        // ASCII in any case.
        let xml = String::from_utf8_lossy(xml);
        let mut rest = &*xml;
        let mut open = vec![Self::default()];
        while let Some((text, markup)) = rest.split_once('<') {
            let depth = open.len();
            let inside = open.last_mut()?;
            write_out(text, &mut inside.text);
            rest = if let Some(comment) = markup.strip_prefix("!--") {
                comment.split_once("-->")?.1
            } else if let Some(data) = markup.strip_prefix("![CDATA[") {
                let (data, rest) = data.split_once("]]>")?;
                inside.text.push_str(data);
                rest
            } else if let Some(said) = markup.strip_prefix('?') {
                said.split_once("?>")?.1
            } else if let Some(end) = markup.strip_prefix('/') {
                let (name, rest) = end.split_once('>')?;
                let done = open.pop()?;
                if done.name != own_name(name)? {
                    return None;
                }
                open.last_mut()?.children.push(done);
                rest
            } else {
                let (tag, rest) = start_tag(markup)?;
                let empty = tag.strip_suffix('/');
                let new = Self {
                    name: own_name(empty.unwrap_or(tag))?.to_string(),
                    ..Self::default()
                };
                if empty.is_some() {
                    inside.children.push(new);
                } else if depth <= DEPTH_MAX {
                    open.push(new);
                } else {
                    return None;
                }
                rest
            };
        }
        let all = open.pop().filter(|_| open.is_empty())?;
        all.children.into_iter().next()
    }

    /// Write it as XML again, with nothing in it but elements and text.
    fn write(&self, out: &mut String) {
        out.extend(["<", &self.name, ">"]);
        for c in self.text.trim().chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                c => out.push(c),
            }
        }
        for child in &self.children {
            child.write(out);
        }
        out.extend(["</", &self.name, ">"]);
    }

    fn all<'a>(&'a self, name: &'static str) -> impl Iterator<Item = &'a Self> {
        self.children.iter().filter(move |c| c.name == name)
    }

    fn child(&self, name: &'static str) -> Option<&Self> {
        self.all(name).next()
    }

    /// The text of the first element called `name` in it, unless that is empty.
    fn says(&self, name: &'static str) -> Option<&str> {
        let text = self.child(name)?.text.trim();
        (!text.is_empty()).then_some(text)
    }
}

/// A start tag up to its `>`, and what comes behind it. The value of an
/// attribute may have one too.
fn start_tag(markup: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    let end = markup.bytes().position(|b| {
        match quote {
            Some(q) if q == b => quote = None,
            Some(_) => {}
            None if matches!(b, b'"' | b'\'') => quote = Some(b),
            None => return b == b'>',
        }
        false
    })?;
    Some((&markup[..end], &markup[end + 1..]))
}

/// The name in a tag, without its namespace. That of `<!DOCTYPE` is none.
fn own_name(tag: &str) -> Option<&str> {
    let name = tag.split_ascii_whitespace().next()?.rsplit(':').next()?;
    let fine = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    let starts = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
    (starts && name.bytes().all(fine)).then_some(name)
}

/// Add `text` to `out` with the entities that XML itself knows written out.
/// Any other `&` stays: some routers write addresses with a bare one.
fn write_out(text: &str, out: &mut String) {
    let mut parts = text.split('&');
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        let known = part
            .split_once(';')
            .and_then(|(name, rest)| Some((entity(name)?, rest)));
        let (c, rest) = known.unwrap_or(('&', part));
        out.push(c);
        out.push_str(rest);
    }
}

fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix('x') {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?)
        }
    }
}

/// Everything a device's bytes go through (see [`crate::fuzz`]).
#[cfg(fuzzing)]
pub(crate) fn read_from_a_device(data: &[u8]) {
    let from = IpAddr::from([192, 168, 1, 1]);
    if let Some(url) = location(data, from, &[]) {
        let there = place(&url, from, &[]).map(|at| at.ip());
        assert_eq!(there, Some(from), "{url}");
    }
    let Some(root) = Element::read(data) else {
        return;
    };
    let _ = root.all("device").find_map(port_service);
    let _ = actions(&root);
    // What `igd-next` gets is what was read, and says the same to it.
    let mut written = String::new();
    root.write(&mut written);
    let again = Element::read(written.as_bytes()).expect("what we wrote ourselves");
    let mut twice = String::new();
    again.write(&mut twice);
    assert_eq!(written, twice);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn read(xml: &str) -> Option<Element> {
        Element::read(xml.as_bytes())
    }

    fn written(e: &Element) -> String {
        let mut out = String::new();
        e.write(&mut out);
        out
    }

    #[test]
    fn what_routers_write_is_read() {
        let xml = "\u{feff}<?xml version=\"1.0\"?>\r\n<!-- <b>no</b> -->\
            <s:a xmlns:s='x>y' s:z=\"</b>\"> <b c='1'/><s:b >1 &amp; 2 &lt;&#65;&#x42;</s:b>\
            <c><![CDATA[<b>&amp;]]></c><d>http://h/?a=1&b=2;&x;</d></s:a>\n";
        let a = read(xml).expect("well formed");
        assert_eq!(a.name, "a");
        let texts: Vec<_> = a.children.iter().map(|c| (&*c.name, &*c.text)).collect();
        assert_eq!(
            texts,
            [
                ("b", ""),
                ("b", "1 & 2 <AB"),
                ("c", "<b>&amp;"),
                ("d", "http://h/?a=1&b=2;&x;"),
            ]
        );
        assert_eq!(a.says("b"), None, "the first one is empty");
        assert_eq!(a.says("c"), Some("<b>&amp;"));
        let latin = b"<a><n>Ger\xe4t</n><b>1</b></a>";
        let latin = Element::read(latin).expect("Latin-1");
        assert_eq!(latin.says("b"), Some("1"));
    }

    #[test]
    fn what_is_no_plain_xml_is_refused() {
        let deep = |n: usize| "<a>".repeat(n) + &"</a>".repeat(n);
        assert!(read(&deep(DEPTH_MAX)).is_some());
        for xml in [
            "",
            "a",
            "<a>",
            "</a>",
            "<a></b>",
            "<a",
            "<a b='>",
            "<a><!-- </a>",
            "<a><![CDATA[ </a>",
            "<?xml <a></a>",
            "<!DOCTYPE a [<!ENTITY b 'c'>]><a>&b;</a>",
            "<!doctype a><a></a>",
            "<a><!ENTITY b 'c'></a>",
            "<a&b></a&b>",
            "<1></1>",
            &deep(DEPTH_MAX + 1),
        ] {
            assert_eq!(read(xml), None, "{xml}");
        }
        let utf16: Vec<u8> = "<!DOCTYPE a><a></a>"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(Element::read(&utf16), None);
    }

    fn element() -> impl Strategy<Value = Element> {
        let text = "[ -~äß]{0,12}".prop_map(|t| t.trim().to_string());
        let leaf = ("[a-c]", text.clone()).prop_map(|(name, text)| Element {
            name,
            text,
            children: Vec::new(),
        });
        leaf.prop_recursive(4, 32, 4, move |inner| {
            let children = proptest::collection::vec(inner, 0..4);
            ("[a-c]", text.clone(), children).prop_map(|(name, text, children)| Element {
                name,
                text,
                children,
            })
        })
    }

    proptest! {
        #[test]
        fn what_is_written_is_read_again(e in element()) {
            prop_assert_eq!(read(&written(&e)), Some(e));
        }

        /// Whatever comes: it is read or not, and what it becomes is no longer
        /// than it was, but for `&`, which takes five characters.
        #[test]
        fn nothing_grows(xml in "(<[/!?]?[a-b:]{0,2}[ '\"/]{0,2}>|&(amp|#65|a);|&|]]>|-->|<!--|<!\\[CDATA\\[|[<>a-c ]){0,40}") {
            if let Some(e) = read(&xml) {
                let named: usize = 2 * written(&e).matches('<').count();
                prop_assert!(written(&e).len() <= 5 * xml.len() + 8 * named, "{xml}");
            }
        }
    }
}
