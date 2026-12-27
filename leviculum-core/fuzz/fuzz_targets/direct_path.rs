#![no_main]
//! Fuzz what a direct path between two nodes is agreed on with: the messages of
//! a peer (`direct_link::wire::Signal`), the state machine they drive
//! (`direct_link::Session`), and the datagrams that strangers send to its
//! socket. Must return `Err`/`None` on malformed input, never panic / overflow
//! / hang, and what was read must say the same once it is written again.
use core::net::SocketAddr;

use leviculum_core::direct_link::wire::{
    self, ProbeProtocol, Signal, MSG_UPGRADE_PATH_MTU, MSG_UPGRADE_REQUEST,
};
use leviculum_core::direct_link::{nat, Session, Step};
use libfuzzer_sys::fuzz_target;

mod script;
use script::Script;

fn from_strangers(data: &[u8]) {
    let from = SocketAddr::from(([203, 0, 113, 1], 9));
    let _ = wire::parse_rnsp_request(data);
    let _ = wire::parse_rnsp_response(data, &[0; 16]);
    let _ = wire::parse_rnsp_change_request(data);
    let _ = wire::parse_rnsp_change_response(data, &[0; 16]);
    let _ = wire::parse_stun_binding_request(data);
    let _ = wire::parse_stun_binding_response(data, &[0; 12]);
    let _ = wire::parse_punch_frame(data, &[0; 16], &[0; 32]);
    let _ = wire::parse_mtu_probe(data, &[0; 16], &[0; 32]);
    let _ = nat::answer_peer_probe(data, &from);
}

fuzz_target!(|data: &[u8]| {
    from_strangers(data);

    let mut script = Script(data);
    let facilitator = SocketAddr::from(([192, 0, 2, 1], 4242));
    let public = SocketAddr::from(([198, 51, 100, 7], 5000));
    let (id, token) = ([0; 16], [0; 32]);
    let (mut session, _) = match script.byte() & 1 {
        0 => Session::initiate(id, token, facilitator, ProbeProtocol::Rnsp, 0),
        _ => {
            let there = SocketAddr::from(([203, 0, 113, 1], 9));
            let protocol = ProbeProtocol::Stun;
            Session::respond(id, token, facilitator, there, Vec::new(), protocol, 0)
        }
    };
    let mut now = 0;
    while let Some(step) = script.step() {
        let (kind, with) = (step % 8, step / 8);
        let steps = match kind {
            0..=2 => {
                let types = MSG_UPGRADE_PATH_MTU - MSG_UPGRADE_REQUEST + 1;
                let msgtype = MSG_UPGRADE_REQUEST + u16::from(with) % types;
                let Ok(signal) = Signal::decode(msgtype, script.bytes()) else {
                    continue;
                };
                let again = Signal::decode(signal.msgtype(), &signal.encode());
                assert_eq!(again.as_ref(), Ok(&signal));
                session.signal(&signal, now)
            }
            3 | 4 => {
                let ports = script.bytes().iter().map(|p| u16::from(*p) << 7);
                session.probed_with_candidates(public, vec![facilitator], ports.collect(), now)
            }
            5 => {
                let mtu = (with & 2 != 0).then(|| script.number() as u32);
                session.punched_with_mtu(with & 1 != 0, mtu, now)
            }
            6 => session.probe_failed(),
            _ => {
                now += script.number() as u64;
                session.poll(now)
            }
        };
        let _ = (
            session.move_mtu(),
            session.reversal(),
            session.deadline_ms(),
        );
        if steps.iter().any(|s| matches!(s, Step::Failed(_))) {
            return;
        }
    }
});
