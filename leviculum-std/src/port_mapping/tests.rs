//! +ciris (gap 1, from leviculum#101's tests): the real protocol clients
//! against fake gateways on loopback (a NAT-PMP/PCP responder on UDP 5351,
//! an SSDP plus SOAP IGD), and the session mapper over them. Nothing here
//! talks to a real router. The schedule's own tests, on mocks and tokio's
//! paused clock, are in `session.rs`.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::engine::{MapError, MapRequest, MappingClient, PortKey};
use super::*;
use crate::sync_ext::MutexRecover;

/// The router's public address in every fake: a documentation address.
const PUBLIC: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 7);

fn tcp(port: u16) -> PortKey {
    PortKey {
        protocol: MappingProtocol::Tcp,
        internal_port: port,
    }
}

// The real clients against fake gateways on loopback

#[cfg(feature = "port-mapping")]
mod against_fakes {
    use super::*;
    use crate::port_mapping::clients::{NatPmpClient, PcpClient, ReclaimOnce, UpnpClient};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};

    /// The fake NAT-PMP/PCP gateway needs UDP 5351 on loopback, which only
    /// one test can hold at a time.
    static PMP_PORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Clone)]
    struct PmpBehaviour {
        speaks_pcp: bool,
        external: Ipv4Addr,
        /// Assign this external port instead of the suggested one.
        assign: Option<u16>,
        lifetime: u32,
    }

    /// A NAT-PMP (RFC 6886) and PCP (RFC 6887) responder on
    /// 127.0.0.1:5351. Records every request.
    struct FakePmp {
        requests: Arc<Mutex<Vec<Vec<u8>>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakePmp {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn bind_5351() -> Option<UdpSocket> {
        for _ in 0..50 {
            match UdpSocket::bind("127.0.0.1:5351").await {
                Ok(s) => return Some(s),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        None
    }

    impl FakePmp {
        async fn start(b: PmpBehaviour) -> Option<FakePmp> {
            let Some(socket) = bind_5351().await else {
                eprintln!("UDP 127.0.0.1:5351 is taken on this host; skipping");
                return None;
            };
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&requests);
            let task = tokio::spawn(async move {
                let mut buf = [0u8; 1100];
                loop {
                    let Ok((n, from)) = socket.recv_from(&mut buf).await else {
                        return;
                    };
                    let req = buf[..n].to_vec();
                    log.lock_recover().push(req.clone());
                    if let Some(resp) = answer(&b, &req) {
                        let _ = socket.send_to(&resp, from).await;
                    }
                }
            });
            Some(FakePmp { requests, task })
        }
        fn requests(&self) -> Vec<Vec<u8>> {
            self.requests.lock_recover().clone()
        }
    }

    fn answer(b: &PmpBehaviour, req: &[u8]) -> Option<Vec<u8>> {
        let epoch = 1000u32.to_be_bytes();
        match req.first()? {
            0 => {
                let op = *req.get(1)?;
                if op == 0 {
                    let mut r = vec![0, 128, 0, 0];
                    r.extend_from_slice(&epoch);
                    r.extend_from_slice(&b.external.octets());
                    return Some(r);
                }
                // MAP UDP (1) or TCP (2): 12-byte request.
                let internal = u16::from_be_bytes([req[4], req[5]]);
                let suggested = u16::from_be_bytes([req[6], req[7]]);
                let lifetime = u32::from_be_bytes([req[8], req[9], req[10], req[11]]);
                let (ext, life) = if lifetime == 0 {
                    (0, 0)
                } else {
                    (b.assign.unwrap_or(suggested.max(internal)), b.lifetime)
                };
                let mut r = vec![0, 128 + op, 0, 0];
                r.extend_from_slice(&epoch);
                r.extend_from_slice(&internal.to_be_bytes());
                r.extend_from_slice(&ext.to_be_bytes());
                r.extend_from_slice(&life.to_be_bytes());
                Some(r)
            }
            2 if !b.speaks_pcp => {
                // NAT-PMP-only: UNSUPP_VERSION in NAT-PMP's format.
                let mut r = vec![0, 128 + req[1], 0, 1];
                r.extend_from_slice(&epoch);
                Some(r)
            }
            2 => {
                // PCP MAP: 24-byte header, 36-byte opcode body.
                if req.len() < 60 || req[1] != 1 {
                    return None;
                }
                let lifetime = u32::from_be_bytes([req[4], req[5], req[6], req[7]]);
                let suggested = u16::from_be_bytes([req[42], req[43]]);
                let internal = u16::from_be_bytes([req[40], req[41]]);
                let (ext, life) = if lifetime == 0 {
                    (0, 0)
                } else {
                    (b.assign.unwrap_or(suggested.max(internal)), b.lifetime)
                };
                let mut r = vec![2, 0x81, 0, 0];
                r.extend_from_slice(&life.to_be_bytes());
                r.extend_from_slice(&epoch);
                r.extend_from_slice(&[0; 12]);
                r.extend_from_slice(&req[24..36]); // nonce
                r.push(req[36]); // protocol
                r.extend_from_slice(&[0; 3]);
                r.extend_from_slice(&internal.to_be_bytes());
                r.extend_from_slice(&ext.to_be_bytes());
                r.extend_from_slice(&std::net::Ipv4Addr::to_ipv6_mapped(&b.external).octets());
                Some(r)
            }
            _ => None,
        }
    }

    const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

    fn req(port: u16) -> MapRequest {
        MapRequest {
            key: tcp(port),
            lease_secs: 7200,
            external_port: port,
        }
    }

    #[tokio::test]
    async fn pcp_maps_renews_and_deletes_against_a_loopback_gateway() {
        let _port = PMP_PORT.lock().await;
        let Some(fake) = FakePmp::start(PmpBehaviour {
            speaks_pcp: true,
            external: PUBLIC,
            assign: Some(40001),
            lifetime: 3600,
        })
        .await
        else {
            return;
        };
        let client = PcpClient::new(crab_nat::GatewayAddress::IpV4(LOOPBACK), LOOPBACK.into());
        let lease = client.map(&req(4242)).await.expect("PCP maps");
        assert_eq!(lease.external, SocketAddr::new(PUBLIC.into(), 40001));
        assert_eq!(lease.lifetime_secs, 3600);
        // A renewal goes out with the same nonce, as RFC 6887 requires.
        client.map(&req(4242)).await.expect("PCP renews");
        client.unmap(tcp(4242), &lease).await.expect("PCP deletes");
        let reqs = fake.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0][24..36], reqs[1][24..36], "same nonce");
        assert_eq!(&reqs[2][4..8], &[0, 0, 0, 0], "a delete is lifetime 0");
    }

    #[tokio::test]
    async fn a_natpmp_only_gateway_turns_pcp_away_and_natpmp_maps() {
        let _port = PMP_PORT.lock().await;
        let Some(fake) = FakePmp::start(PmpBehaviour {
            speaks_pcp: false,
            external: PUBLIC,
            assign: None,
            lifetime: 7200,
        })
        .await
        else {
            return;
        };
        let pcp = PcpClient::new(crab_nat::GatewayAddress::IpV4(LOOPBACK), LOOPBACK.into());
        assert!(matches!(
            pcp.map(&req(4242)).await,
            Err(MapError::Unsupported(..))
        ));
        let pmp = NatPmpClient::new(LOOPBACK);
        let lease = pmp.map(&req(4242)).await.expect("NAT-PMP maps");
        assert_eq!(lease.external, SocketAddr::new(PUBLIC.into(), 4242));
        pmp.unmap(tcp(4242), &lease).await.expect("NAT-PMP deletes");
        let last = fake.requests().last().cloned().unwrap();
        assert_eq!(last[0], 0);
        assert_eq!(&last[8..12], &[0, 0, 0, 0], "a delete is lifetime 0");
    }

    // UPnP

    #[derive(Clone, Default)]
    struct IgdBehaviour {
        /// Answer AddPortMapping with a lease other than 0 with 725.
        permanent_only: bool,
        /// Answer AddPortMapping for this external port with 718.
        taken: Option<u16>,
        /// Answer GetGenericPortMappingEntry with 401, as an IGD that
        /// cannot list its table.
        no_listing: bool,
        /// The router's mapping table.
        table: Arc<Mutex<Vec<FakeEntry>>>,
        /// Answer AddAnyPortMapping with 718.
        any_fails: bool,
        /// Answer DeletePortMapping with 606 (not authorized).
        delete_refuses: bool,
        /// Never answer DeletePortMapping.
        delete_hangs: bool,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct FakeEntry {
        ext: u16,
        proto: String,
        int_port: u16,
        client: String,
        desc: String,
    }

    fn entry(ext: u16, proto: &str, int_port: u16, client: &str, desc: &str) -> FakeEntry {
        FakeEntry {
            ext,
            proto: proto.into(),
            int_port,
            client: client.into(),
            desc: desc.into(),
        }
    }

    /// An IGDv2 on loopback: an SSDP responder, the device and service
    /// descriptions, and a SOAP control endpoint. Records each action.
    struct FakeIgd {
        ssdp: SocketAddr,
        actions: Arc<Mutex<Vec<String>>>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }

    impl Drop for FakeIgd {
        fn drop(&mut self) {
            for t in &self.tasks {
                t.abort();
            }
        }
    }

    const SERVICE: &str = "urn:schemas-upnp-org:service:WANIPConnection:2";

    fn device_xml() -> String {
        format!(
            r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <device>
  <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:2</deviceType>
  <deviceList><device>
   <deviceType>urn:schemas-upnp-org:device:WANDevice:2</deviceType>
   <deviceList><device>
    <deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:2</deviceType>
    <serviceList><service>
     <serviceType>{SERVICE}</serviceType>
     <serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId>
     <SCPDURL>/scpd.xml</SCPDURL>
     <controlURL>/ctl</controlURL>
     <eventSubURL>/evt</eventSubURL>
    </service></serviceList>
   </device></deviceList>
  </device></deviceList>
 </device>
</root>"#
        )
    }

    fn scpd_xml() -> String {
        let action = |name: &str, args: &[&str]| {
            let args: String = args
                .iter()
                .map(|a| {
                    format!(
                        "<argument><name>{a}</name><direction>in</direction>\
                         <relatedStateVariable>X</relatedStateVariable></argument>"
                    )
                })
                .collect();
            format!("<action><name>{name}</name><argumentList>{args}</argumentList></action>")
        };
        let add = [
            "NewRemoteHost",
            "NewExternalPort",
            "NewProtocol",
            "NewInternalPort",
            "NewInternalClient",
            "NewEnabled",
            "NewPortMappingDescription",
            "NewLeaseDuration",
        ];
        format!(
            r#"<?xml version="1.0"?><scpd xmlns="urn:schemas-upnp-org:service-1-0"><actionList>{}{}{}{}</actionList></scpd>"#,
            action("AddPortMapping", &add),
            action("AddAnyPortMapping", &add),
            action(
                "DeletePortMapping",
                &["NewRemoteHost", "NewExternalPort", "NewProtocol"]
            ),
            action("GetExternalIPAddress", &[]),
        )
    }

    fn soap(body: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>{body}</s:Body></s:Envelope>"#
        )
    }

    fn fault(code: u16, desc: &str) -> String {
        soap(&format!(
            r#"<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode><errorDescription>{desc}</errorDescription></UPnPError></detail></s:Fault>"#
        ))
    }

    fn tag(body: &str, name: &str) -> Option<String> {
        let open = format!("<{name}>");
        let start = body.find(&open)? + open.len();
        let end = body[start..].find('<')? + start;
        Some(body[start..end].to_string())
    }

    fn control(b: &IgdBehaviour, action: &str, body: &str) -> (u16, String) {
        let u = format!("u:{action}Response xmlns:u=\"{SERVICE}\"");
        let ok = |inner: &str| (200, soap(&format!("<{u}>{inner}</u:{action}Response>")));
        match action {
            "GetExternalIPAddress" => ok(&format!(
                "<NewExternalIPAddress>{PUBLIC}</NewExternalIPAddress>"
            )),
            "AddPortMapping" => {
                let lease = tag(body, "NewLeaseDuration").unwrap_or_default();
                let port: u16 = tag(body, "NewExternalPort")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(0);
                let new = entry(
                    port,
                    &tag(body, "NewProtocol").unwrap_or_default(),
                    tag(body, "NewInternalPort")
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(0),
                    &tag(body, "NewInternalClient").unwrap_or_default(),
                    &tag(body, "NewPortMappingDescription").unwrap_or_default(),
                );
                let mut table = b.table.lock_recover();
                let held = table
                    .iter()
                    .position(|e| e.ext == new.ext && e.proto == new.proto);
                if b.permanent_only && lease != "0" {
                    (500, fault(725, "OnlyPermanentLeasesSupported"))
                } else if b.taken == Some(port)
                    || held.is_some_and(|i| table[i].client != new.client)
                {
                    (500, fault(718, "ConflictInMappingEntry"))
                } else {
                    // Same port, same client: the entry is replaced.
                    match held {
                        Some(i) => table[i] = new,
                        None => table.push(new),
                    }
                    ok("")
                }
            }
            "AddAnyPortMapping" if b.any_fails => (500, fault(718, "ConflictInMappingEntry")),
            "AddAnyPortMapping" => ok("<NewReservedPort>50000</NewReservedPort>"),
            "DeletePortMapping" if b.delete_refuses => (500, fault(606, "Action not authorized")),
            "DeletePortMapping" => {
                let port: u16 = tag(body, "NewExternalPort")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(0);
                let proto = tag(body, "NewProtocol").unwrap_or_default();
                b.table
                    .lock_recover()
                    .retain(|e| !(e.ext == port && e.proto == proto));
                ok("")
            }
            "GetGenericPortMappingEntry" if b.no_listing => (500, fault(401, "Invalid Action")),
            "GetGenericPortMappingEntry" => {
                let index: usize = tag(body, "NewPortMappingIndex")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(usize::MAX);
                match b.table.lock_recover().get(index) {
                    None => (500, fault(713, "SpecifiedArrayIndexInvalid")),
                    Some(e) => ok(&format!(
                        "<NewRemoteHost></NewRemoteHost><NewExternalPort>{}</NewExternalPort>\
                         <NewProtocol>{}</NewProtocol><NewInternalPort>{}</NewInternalPort>\
                         <NewInternalClient>{}</NewInternalClient><NewEnabled>1</NewEnabled>\
                         <NewPortMappingDescription>{}</NewPortMappingDescription>\
                         <NewLeaseDuration>0</NewLeaseDuration>",
                        e.ext, e.proto, e.int_port, e.client, e.desc
                    )),
                }
            }
            _ => (500, fault(401, "Invalid Action")),
        }
    }

    async fn serve_http(
        stream: tokio::net::TcpStream,
        b: IgdBehaviour,
        log: Arc<Mutex<Vec<String>>>,
    ) {
        let mut stream = stream;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        // Read the head, then the body by Content-Length.
        let (head, mut body) = loop {
            let Ok(n) = stream.read(&mut chunk).await else {
                return;
            };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_string();
                break (head, buf[i + 4..].to_vec());
            }
        };
        let length = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while body.len() < length {
            let Ok(n) = stream.read(&mut chunk).await else {
                return;
            };
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&body).to_string();
        let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
        let (status, text) = if head.starts_with("GET") && path == "/desc.xml" {
            (200, device_xml())
        } else if head.starts_with("GET") && path == "/scpd.xml" {
            (200, scpd_xml())
        } else if head.starts_with("POST") && path == "/ctl" {
            let action = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("soapaction").then(|| {
                        v.trim()
                            .trim_matches('"')
                            .rsplit('#')
                            .next()
                            .map(str::to_string)
                    })?
                })
                .unwrap_or_default();
            log.lock_recover().push(format!(
                "{action} ext={} lease={}",
                tag(&body, "NewExternalPort").unwrap_or_default(),
                tag(&body, "NewLeaseDuration").unwrap_or_default()
            ));
            if action == "DeletePortMapping" && b.delete_hangs {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            control(&b, &action, &body)
        } else {
            (404, String::new())
        };
        let reason = if status == 200 { "OK" } else { "Error" };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    impl FakeIgd {
        async fn start(b: IgdBehaviour) -> FakeIgd {
            let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http_port = http.local_addr().unwrap().port();
            let ssdp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let ssdp_addr = ssdp.local_addr().unwrap();
            let actions = Arc::new(Mutex::new(Vec::new()));
            let ssdp_task = tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, from)) = ssdp.recv_from(&mut buf).await else {
                        return;
                    };
                    if !String::from_utf8_lossy(&buf[..n]).starts_with("M-SEARCH") {
                        continue;
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\nUSN: uuid:fake::urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\nEXT:\r\nSERVER: fake/1 UPnP/1.1 fake/1\r\nLOCATION: http://127.0.0.1:{http_port}/desc.xml\r\n\r\n"
                    );
                    let _ = ssdp.send_to(resp.as_bytes(), from).await;
                }
            });
            let log = Arc::clone(&actions);
            let http_task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = http.accept().await else {
                        return;
                    };
                    tokio::spawn(serve_http(stream, b.clone(), Arc::clone(&log)));
                }
            });
            FakeIgd {
                ssdp: ssdp_addr,
                actions,
                tasks: vec![ssdp_task, http_task],
            }
        }
        /// The actions, less the table reads of the start-up reclaim.
        fn actions(&self) -> Vec<String> {
            self.actions
                .lock_recover()
                .iter()
                .filter(|a| !a.starts_with("GetGenericPortMappingEntry"))
                .cloned()
                .collect()
        }
        fn listings(&self) -> usize {
            self.actions
                .lock_recover()
                .iter()
                .filter(|a| a.starts_with("GetGenericPortMappingEntry"))
                .count()
        }
    }

    const TAG: &str = "abcdefabcdef";

    fn upnp(igd: &FakeIgd, _tcp_ports: &[u16]) -> UpnpClient {
        UpnpClient::new(
            LOOPBACK,
            igd.ssdp,
            TAG.into(),
            Arc::new(ReclaimOnce::new(Arc::default())),
        )
        .trusting(LOOPBACK.into())
    }

    /// A crash leaves this node's session mappings in the router's table
    /// (IGDv1 routers grant only permanent ones). The first time this
    /// process finds the gateway it deletes every one of them, and nothing
    /// else: another node's, another host's, this node's listener mapping
    /// (#101, no `dl:`), or anyone else's. The reclaim runs once.
    #[tokio::test]
    async fn our_stale_session_mappings_are_deleted_once_and_nothing_else_is_touched() {
        let ours = |p: u16| format!("leviculum:{TAG}:dl:udp/{p}");
        let others = vec![
            entry(
                42000,
                "UDP",
                4242,
                "127.0.0.1",
                "leviculum:ffffffffffff:dl:udp/4242",
            ),
            entry(42001, "UDP", 4243, "127.0.0.9", &ours(4243)),
            entry(
                42002,
                "TCP",
                5555,
                "127.0.0.1",
                &format!("leviculum:{TAG}:tcp/5555"),
            ),
            entry(3074, "UDP", 3074, "127.0.0.5", "Game console"),
        ];
        let mut table = vec![entry(41000, "UDP", 50001, "127.0.0.1", &ours(50001))];
        table.extend(others.clone());
        table.push(entry(41001, "UDP", 50002, "127.0.0.1", &ours(50002)));
        let b = IgdBehaviour {
            table: Arc::new(Mutex::new(table)),
            ..Default::default()
        };
        let igd = FakeIgd::start(b.clone()).await;
        let counter = Arc::new(super::super::session::ReclaimCount::default());
        let client = UpnpClient::new(
            LOOPBACK,
            igd.ssdp,
            TAG.into(),
            Arc::new(ReclaimOnce::new(Arc::clone(&counter))),
        )
        .trusting(LOOPBACK.into());
        let lease = client.map(&req(4242)).await.expect("UPnP maps");
        assert_eq!(lease.external.port(), 4242);
        assert_eq!(counter.0.load(std::sync::atomic::Ordering::Relaxed), 2);
        let after = b.table.lock_recover().clone();
        assert_eq!(after[..others.len()], others[..], "only our leftovers went");
        let listings = igd.listings();
        client.unmap(tcp(4242), &lease).await.unwrap();
        client.map(&req(4244)).await.expect("UPnP maps again");
        assert_eq!(igd.listings(), listings, "the reclaim runs once");
    }

    #[tokio::test]
    async fn a_taken_port_the_router_cannot_replace_is_port_taken() {
        let igd = FakeIgd::start(IgdBehaviour {
            taken: Some(4242),
            any_fails: true,
            ..Default::default()
        })
        .await;
        let err = upnp(&igd, &[4242]).map(&req(4242)).await.unwrap_err();
        assert!(
            matches!(err, MapError::Refused(FailReason::PortTaken, _)),
            "{err:?}"
        );
    }

    #[test]
    fn failures_map_to_their_causes() {
        use crate::port_mapping::clients::{pcp_err, pmp_err, upnp_err};
        let cause = |e: MapError| (matches!(e, MapError::Unsupported(..)), e.cause());
        // Silence: a timeout, and the next method is tried.
        assert_eq!(
            cause(pcp_err(crab_nat::pcp::Failure::Timeout)),
            (true, FailReason::Timeout)
        );
        assert_eq!(
            cause(pmp_err(crab_nat::natpmp::Failure::Timeout)),
            (true, FailReason::Timeout)
        );
        // Nothing listens on 5351 (ICMP refused): no such protocol here.
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert_eq!(
            cause(pcp_err(crab_nat::pcp::Failure::Socket(refused))),
            (true, FailReason::Unsupported)
        );
        // The gateway said no.
        assert_eq!(
            cause(pcp_err(crab_nat::pcp::Failure::NotAuthorized(0))),
            (false, FailReason::Refused)
        );
        assert_eq!(
            cause(pmp_err(crab_nat::natpmp::Failure::NotAuthorized)),
            (false, FailReason::Refused)
        );
        use igd_next::RequestError as R;
        assert_eq!(
            cause(upnp_err(&R::ErrorCode(
                718,
                "ConflictInMappingEntry".into()
            ))),
            (false, FailReason::PortTaken)
        );
        assert_eq!(
            cause(upnp_err(&R::ErrorCode(606, "Action not authorized".into()))),
            (false, FailReason::Refused)
        );
        // A malformed answer is a protocol fault, and its body (which can
        // hold the external address) stays out of the detail.
        let bad = upnp_err(&R::InvalidResponse("<x>203.0.113.7</x>".into()));
        assert_eq!(bad.cause(), FailReason::Protocol);
        assert!(!bad.detail().contains("203.0.113.7"));
    }

    #[test]
    fn the_upnp_tag_is_stable_short_and_not_the_identity() {
        let id = [0x11u8; 16];
        let tag = crate::port_mapping::upnp_tag(&id);
        assert_eq!(tag.len(), 12);
        assert!(tag.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(tag, crate::port_mapping::upnp_tag(&id));
        assert_ne!(tag, crate::port_mapping::upnp_tag(&[0x12u8; 16]));
        assert!(!"11111111111111111111111111111111".contains(&tag));
    }

    #[tokio::test]
    async fn upnp_maps_the_internal_port_and_deletes_it() {
        let igd = FakeIgd::start(IgdBehaviour::default()).await;
        let client = upnp(&igd, &[4242]);
        let lease = client.map(&req(4242)).await.expect("UPnP maps");
        assert_eq!(lease.external, SocketAddr::new(PUBLIC.into(), 4242));
        assert_eq!(lease.lifetime_secs, 7200);
        client.unmap(tcp(4242), &lease).await.expect("UPnP deletes");
        assert_eq!(
            igd.actions(),
            vec![
                "AddPortMapping ext=4242 lease=7200",
                "GetExternalIPAddress ext= lease=",
                "DeletePortMapping ext=4242 lease=",
            ]
        );
    }

    #[tokio::test]
    async fn upnp_falls_back_to_a_permanent_lease_when_that_is_all_the_router_grants() {
        let igd = FakeIgd::start(IgdBehaviour {
            permanent_only: true,
            ..Default::default()
        })
        .await;
        let client = upnp(&igd, &[4242]);
        let lease = client.map(&req(4242)).await.expect("UPnP maps");
        assert_eq!(lease.lifetime_secs, 0);
        assert_eq!(
            igd.actions()[..2],
            [
                "AddPortMapping ext=4242 lease=7200".to_string(),
                "AddPortMapping ext=4242 lease=0".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn a_taken_upnp_port_gets_a_router_chosen_one() {
        let igd = FakeIgd::start(IgdBehaviour {
            taken: Some(4242),
            ..Default::default()
        })
        .await;
        let client = upnp(&igd, &[4242]);
        let lease = client.map(&req(4242)).await.expect("UPnP maps");
        assert_eq!(lease.external, SocketAddr::new(PUBLIC.into(), 50000));
        client.unmap(tcp(4242), &lease).await.unwrap();
        let actions = igd.actions();
        assert!(actions[1].starts_with("AddAnyPortMapping"), "{actions:?}");
        assert_eq!(
            actions.last().unwrap(),
            "DeletePortMapping ext=50000 lease="
        );
    }

    #[tokio::test]
    async fn no_upnp_answer_is_unsupported_not_refused() {
        // A bound socket that never answers.
        let mute = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UpnpClient::new(
            LOOPBACK,
            mute.local_addr().unwrap(),
            TAG.into(),
            Arc::new(ReclaimOnce::new(Arc::default())),
        );
        assert!(matches!(
            client.map(&req(4242)).await,
            Err(MapError::Unsupported(..))
        ));
    }

    /// The session mapper over the real UPnP client: map, then drop the
    /// handle, and read what the delete did from the counters.
    async fn session_map_then_drop(b: IgdBehaviour) -> crate::port_mapping::PunchPortMapStats {
        use crate::port_mapping::engine::{BoxFut, Discover, Discovered};
        use crate::port_mapping::session::{Counters, SessionPortMapper};
        struct One(Arc<dyn MappingClient>);
        impl Discover for One {
            fn discover(&self) -> BoxFut<'_, Discovered> {
                Box::pin(async move {
                    Discovered {
                        clients: vec![Arc::clone(&self.0)],
                        network: 1,
                    }
                })
            }
        }
        let igd = FakeIgd::start(b).await;
        let client: Arc<dyn MappingClient> = Arc::new(upnp(&igd, &[]));
        let counters = Arc::new(Counters::default());
        let mapper = SessionPortMapper::new(Arc::new(One(client)), Arc::clone(&counters));
        let mut m = mapper.map(4242);
        let ext = m
            .external_by(tokio::time::Instant::now() + Duration::from_secs(10))
            .await;
        assert_eq!(ext, Some(SocketAddr::new(PUBLIC.into(), 4242)));
        assert_eq!(counters.snapshot().held, 1);
        drop(m);
        mapper.shutdown(Duration::from_secs(10)).await;
        counters.snapshot()
    }

    #[tokio::test]
    async fn a_session_mapping_is_deleted_when_its_handle_goes() {
        let s = session_map_then_drop(IgdBehaviour::default()).await;
        assert_eq!(
            (s.mapped_upnp, s.removed, s.remove_failed, s.held),
            (1, 1, 0, 0)
        );
    }

    #[tokio::test]
    async fn a_refused_delete_is_counted_remove_failed() {
        let s = session_map_then_drop(IgdBehaviour {
            permanent_only: true,
            delete_refuses: true,
            ..Default::default()
        })
        .await;
        assert_eq!((s.removed, s.remove_failed, s.held), (0, 1, 0));
    }

    #[tokio::test]
    async fn a_delete_that_never_answers_is_counted_remove_failed() {
        let s = session_map_then_drop(IgdBehaviour {
            delete_hangs: true,
            ..Default::default()
        })
        .await;
        assert_eq!((s.removed, s.remove_failed), (0, 1));
    }

    /// The session mapper over the real PCP client and the loopback fake:
    /// PCP maps first, and the delete goes out when the handle goes.
    #[tokio::test]
    async fn the_session_mapper_maps_over_pcp_and_deletes() {
        use crate::port_mapping::engine::{BoxFut, Discover, Discovered};
        use crate::port_mapping::session::{Counters, SessionPortMapper};
        let _port = PMP_PORT.lock().await;
        let Some(fake) = FakePmp::start(PmpBehaviour {
            speaks_pcp: true,
            external: PUBLIC,
            assign: Some(40002),
            lifetime: 1200,
        })
        .await
        else {
            return;
        };
        struct Two(Vec<Arc<dyn MappingClient>>);
        impl Discover for Two {
            fn discover(&self) -> BoxFut<'_, Discovered> {
                Box::pin(async move {
                    Discovered {
                        clients: self.0.clone(),
                        network: 1,
                    }
                })
            }
        }
        let pcp: Arc<dyn MappingClient> = Arc::new(PcpClient::new(
            crab_nat::GatewayAddress::IpV4(LOOPBACK),
            LOOPBACK.into(),
        ));
        let pmp: Arc<dyn MappingClient> = Arc::new(NatPmpClient::new(LOOPBACK));
        let counters = Arc::new(Counters::default());
        let mapper = SessionPortMapper::new(Arc::new(Two(vec![pcp, pmp])), Arc::clone(&counters));
        let mut m = mapper.map(4343);
        let ext = m
            .external_by(tokio::time::Instant::now() + Duration::from_secs(5))
            .await;
        assert_eq!(ext, Some(SocketAddr::new(PUBLIC.into(), 40002)));
        drop(m);
        mapper.shutdown(Duration::from_secs(5)).await;
        let s = counters.snapshot();
        assert_eq!((s.mapped_pcp, s.mapped_nat_pmp, s.removed), (1, 0, 1));
        let reqs = fake.requests();
        assert_eq!(
            &reqs.last().unwrap()[4..8],
            &[0, 0, 0, 0],
            "the delete is lifetime 0"
        );
    }
}
