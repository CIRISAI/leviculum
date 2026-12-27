#![no_main]
//! Fuzz what the node reads from a device that says it is the router
//! (`port_mapping::upnp`): the answer to the search, the XML that describes the
//! device, and its answers to calls. Any device on the network can send them.
//! Must return `None` on malformed input, never panic / overflow / hang.
use leviculum_std::fuzz::router_reply;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    router_reply(data);
});
