//! The page shim: [`WebNode`], the JS-facing API over [`Host`], with the
//! browser's `WebSocket` as the one interface, `setTimeout` as the timer
//! and `performance` as the clock. Single-threaded: `Rc<RefCell<_>>`.
//!
//! Re-entrancy: the event callback is JavaScript and may call back into the
//! node (send a reply, open a link). Every call therefore takes what it
//! needs out of the shared state, releases the borrow, and only then sends
//! frames and runs callbacks ([`flush`]).

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use js_sys::{Function, Object, Reflect, Uint8Array};
use leviculum_core::Clock;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{BinaryType, MessageEvent, WebSocket};

use crate::host::{tick_delay_ms, Backoff, Event, Hash, Host, HostError, WebRng};
use rand_core::RngCore;

#[wasm_bindgen]
extern "C" {
    // Globals of both a window and a worker, so the node runs in either.
    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(handler: &Function, ms: i32) -> i32;
    #[wasm_bindgen(js_name = clearTimeout)]
    fn clear_timeout(id: i32);

    type Performance;
    #[wasm_bindgen(thread_local_v2, js_name = performance)]
    static PERFORMANCE: Performance;
    #[wasm_bindgen(method)]
    fn now(this: &Performance) -> f64;
    #[wasm_bindgen(method, getter, js_name = timeOrigin)]
    fn time_origin(this: &Performance) -> f64;
}

/// Monotonic ms: `performance.timeOrigin + performance.now()`, so the
/// values are epoch-sized (never near zero) and never step back with the
/// wall clock. Wall time for announce timestamps comes from `Date.now()`.
#[derive(Clone, Copy)]
pub struct WebClock {
    origin: f64,
}

impl WebClock {
    fn new() -> Self {
        Self {
            origin: PERFORMANCE.with(|p| p.time_origin()),
        }
    }
}

impl Clock for WebClock {
    fn now_ms(&self) -> u64 {
        (self.origin + PERFORMANCE.with(|p| p.now())) as u64
    }

    fn wall_unix_secs(&self) -> Option<u64> {
        Some((js_sys::Date::now() / 1000.0) as u64)
    }

    fn wall_unix_micros(&self) -> Option<u64> {
        Some((js_sys::Date::now() * 1000.0) as u64)
    }
}

/// The socket and the closures it calls, dropped together.
struct Socket {
    ws: WebSocket,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut()>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onclose(None);
        self.ws.set_onerror(None);
        let _ = self.ws.close();
    }
}

struct Shared {
    host: Host<WebClock>,
    clock: WebClock,
    /// The server to keep a connection to; `None` after `disconnect()`.
    url: Option<String>,
    socket: Option<Socket>,
    /// Bumped per socket, so a late callback of a replaced one is ignored.
    generation: u32,
    backoff: Backoff,
    on_event: Option<Function>,
    tick_timer: Option<i32>,
    tick_closure: Option<Closure<dyn FnMut()>>,
    reconnect_timer: Option<i32>,
    reconnect_closure: Option<Closure<dyn FnMut()>>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(id) = self.tick_timer.take() {
            clear_timeout(id);
        }
        if let Some(id) = self.reconnect_timer.take() {
            clear_timeout(id);
        }
    }
}

fn js_err(e: HostError) -> JsError {
    JsError::new(&e.to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Result<Hash, JsError> {
    let s = s.trim();
    if s.len() != 32 || !s.is_ascii() {
        return Err(js_err(HostError::BadHash));
    }
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        *o =
            u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| js_err(HostError::BadHash))?;
    }
    Ok(out)
}

fn set(obj: &Object, key: &str, value: JsValue) {
    let _ = Reflect::set(obj, &JsValue::from_str(key), &value);
}

/// An [`Event`] as a plain JS object, `{ type, ... }`, hashes as hex.
fn event_to_js(e: Event) -> JsValue {
    let o = Object::new();
    let bytes = |b: &[u8]| JsValue::from(Uint8Array::from(b));
    let (kind, fields): (&str, Vec<(&str, JsValue)>) = match e {
        Event::Connected => ("connected", vec![]),
        Event::Disconnected => ("disconnected", vec![]),
        Event::Announce {
            destination,
            identity,
            app_data,
            hops,
        } => (
            "announce",
            vec![
                ("destination", hex(&destination).into()),
                ("identity", hex(&identity).into()),
                ("appData", bytes(&app_data)),
                ("hops", hops.map_or(JsValue::NULL, |h| h.into())),
            ],
        ),
        Event::PathFound { destination, hops } => (
            "pathFound",
            vec![
                ("destination", hex(&destination).into()),
                ("hops", hops.into()),
            ],
        ),
        Event::LinkEstablished {
            link,
            destination,
            initiator,
        } => (
            "linkEstablished",
            vec![
                ("link", hex(&link).into()),
                ("destination", hex(&destination).into()),
                ("initiator", initiator.into()),
            ],
        ),
        Event::Message {
            link,
            msgtype,
            data,
        } => (
            "message",
            vec![
                ("link", hex(&link).into()),
                ("msgtype", msgtype.into()),
                ("data", bytes(&data)),
            ],
        ),
        Event::LinkData { link, data } => (
            "linkData",
            vec![("link", hex(&link).into()), ("data", bytes(&data))],
        ),
        Event::LinkClosed { link, reason } => (
            "linkClosed",
            vec![("link", hex(&link).into()), ("reason", reason.into())],
        ),
        Event::Packet { destination, data } => (
            "packet",
            vec![
                ("destination", hex(&destination).into()),
                ("data", bytes(&data)),
            ],
        ),
    };
    set(&o, "type", kind.into());
    for (k, v) in fields {
        set(&o, k, v);
    }
    o.into()
}

/// Send what core queued, report what it said, and set the next tick.
/// Called after every entry into the node, with no borrow held.
fn flush(shared: &Rc<RefCell<Shared>>) {
    let (frames, events, ws, callback) = {
        let mut s = shared.borrow_mut();
        let frames = s.host.take_outbox();
        let events = s.host.take_events();
        let ws = s.socket.as_ref().map(|sock| sock.ws.clone());
        reschedule_tick(&mut s);
        (frames, events, ws, s.on_event.clone())
    };
    if let Some(ws) = ws.filter(|ws| ws.ready_state() == WebSocket::OPEN) {
        for f in &frames {
            // A send on a socket that just closed throws; its onclose is
            // already queued and takes the interface down.
            let _ = ws.send_with_u8_array(f);
        }
    }
    if let Some(cb) = callback {
        for e in events {
            // An exception in the page's handler is the page's; the node
            // carries on with the next event.
            let _ = cb.call1(&JsValue::NULL, &event_to_js(e));
        }
    }
}

fn reschedule_tick(s: &mut Shared) {
    if let Some(id) = s.tick_timer.take() {
        clear_timeout(id);
    }
    let delay = tick_delay_ms(s.host.next_deadline(), s.clock.now_ms());
    if let Some(cb) = s.tick_closure.as_ref() {
        s.tick_timer = Some(set_timeout(cb.as_ref().unchecked_ref(), delay as i32));
    }
}

fn open_socket(shared: &Rc<RefCell<Shared>>) -> Result<(), JsError> {
    let weak = Rc::downgrade(shared);
    let mut s = shared.borrow_mut();
    let Some(url) = s.url.clone() else {
        return Ok(());
    };
    s.socket = None;
    s.generation = s.generation.wrapping_add(1);
    let generation = s.generation;
    let ws = WebSocket::new(&url).map_err(|e| {
        JsError::new(&format!(
            "WebSocket({url}): {}",
            e.as_string().unwrap_or_default()
        ))
    })?;
    ws.set_binary_type(BinaryType::Arraybuffer);

    let on_open = {
        let weak = weak.clone();
        Closure::<dyn FnMut()>::new(move || {
            if let Some(shared) = live(&weak, generation) {
                {
                    let mut s = shared.borrow_mut();
                    s.backoff.reset();
                    s.host.wire_up();
                }
                flush(&shared);
            }
        })
    };
    let on_message = {
        let weak = weak.clone();
        Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
            // One Reticulum packet per binary message. Text is not ours.
            let Ok(buf) = ev.data().dyn_into::<js_sys::ArrayBuffer>() else {
                return;
            };
            if let Some(shared) = live(&weak, generation) {
                let frame = Uint8Array::new(&buf).to_vec();
                shared.borrow_mut().host.receive(&frame);
                flush(&shared);
            }
        })
    };
    let on_close = {
        let weak = weak.clone();
        Closure::<dyn FnMut()>::new(move || {
            if let Some(shared) = live(&weak, generation) {
                shared.borrow_mut().host.wire_down();
                schedule_reconnect(&shared);
                flush(&shared);
            }
        })
    };
    ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // An error is always followed by a close; the close does the work.
    ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    s.socket = Some(Socket {
        ws,
        _on_open: on_open,
        _on_message: on_message,
        _on_close: on_close,
    });
    Ok(())
}

/// The shared state, if the node is alive and `generation` is the current
/// socket's.
fn live(weak: &Weak<RefCell<Shared>>, generation: u32) -> Option<Rc<RefCell<Shared>>> {
    let shared = weak.upgrade()?;
    let current = shared.try_borrow().ok()?.generation;
    (current == generation).then_some(shared)
}

fn schedule_reconnect(shared: &Rc<RefCell<Shared>>) {
    let mut s = shared.borrow_mut();
    if s.url.is_none() || s.reconnect_timer.is_some() {
        return;
    }
    let delay = s.backoff.next_delay_ms(WebRng.next_u32());
    if let Some(cb) = s.reconnect_closure.as_ref() {
        s.reconnect_timer = Some(set_timeout(cb.as_ref().unchecked_ref(), delay as i32));
    }
}

/// A Reticulum node in the page: `leviculum-core` with one WebSocket
/// interface to a leviculum node's WebSocket server.
///
/// Hashes (destinations, identities, links) cross the boundary as 32-digit
/// lowercase hex strings, payloads as `Uint8Array`. Call `free()` to stop
/// the node: it closes the socket and clears its timers.
#[wasm_bindgen]
pub struct WebNode {
    shared: Rc<RefCell<Shared>>,
}

#[wasm_bindgen]
impl WebNode {
    /// A node with the identity `secret` (the 64 bytes `identitySecret()`
    /// exported), or with a new identity when it is omitted. Persisting the
    /// secret is the page's job.
    #[wasm_bindgen(constructor)]
    pub fn new(secret: Option<Vec<u8>>) -> Result<WebNode, JsError> {
        let clock = WebClock::new();
        let host = Host::new(secret.as_deref(), clock).map_err(js_err)?;
        let shared = Rc::new(RefCell::new(Shared {
            host,
            clock,
            url: None,
            socket: None,
            generation: 0,
            backoff: Backoff::default(),
            on_event: None,
            tick_timer: None,
            tick_closure: None,
            reconnect_timer: None,
            reconnect_closure: None,
        }));
        let weak = Rc::downgrade(&shared);
        let tick = Closure::<dyn FnMut()>::new({
            let weak = weak.clone();
            move || {
                if let Some(shared) = weak.upgrade() {
                    {
                        let mut s = shared.borrow_mut();
                        s.tick_timer = None;
                        s.host.tick();
                    }
                    flush(&shared);
                }
            }
        });
        let reconnect = Closure::<dyn FnMut()>::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.borrow_mut().reconnect_timer = None;
                if open_socket(&shared).is_err() {
                    schedule_reconnect(&shared);
                }
            }
        });
        {
            let mut s = shared.borrow_mut();
            s.tick_closure = Some(tick);
            s.reconnect_closure = Some(reconnect);
        }
        flush(&shared);
        Ok(WebNode { shared })
    }

    /// The identity's 64-byte private key, to persist and pass back to the
    /// constructor. Treat it as a secret.
    #[wasm_bindgen(js_name = identitySecret)]
    pub fn identity_secret(&self) -> Vec<u8> {
        self.shared.borrow().host.identity_secret()
    }

    /// The identity's hash, hex.
    #[wasm_bindgen(js_name = identityHash)]
    pub fn identity_hash(&self) -> String {
        hex(&self.shared.borrow().host.identity_hash())
    }

    /// Register an inbound destination `appName.aspect...` under this
    /// node's identity; returns its hash, hex. With `acceptLinks`, peers
    /// can open links to it (reported as `linkEstablished`).
    #[wasm_bindgen(js_name = registerDestination)]
    pub fn register_destination(
        &self,
        app_name: &str,
        aspects: Vec<String>,
        accept_links: bool,
    ) -> Result<String, JsError> {
        let aspects: Vec<&str> = aspects.iter().map(String::as_str).collect();
        let hash = self
            .shared
            .borrow_mut()
            .host
            .register_destination(app_name, &aspects, accept_links)
            .map_err(js_err)?;
        Ok(hex(&hash))
    }

    /// Announce one of this node's destinations, with optional app data.
    /// Destinations are also re-announced each time the socket opens.
    pub fn announce(&self, destination: &str, app_data: Option<Vec<u8>>) -> Result<(), JsError> {
        let dest = unhex(destination)?;
        let r = self
            .shared
            .borrow_mut()
            .host
            .announce(&dest, app_data.as_deref());
        flush(&self.shared);
        r.map_err(js_err)
    }

    /// Connect to a node's WebSocket server (`ws://` or `wss://`) and keep
    /// the connection: a close reconnects with backoff (1 s doubling to
    /// 30 s). Replaces any earlier connection.
    pub fn connect(&self, url: &str) -> Result<(), JsError> {
        {
            let mut s = self.shared.borrow_mut();
            if let Some(id) = s.reconnect_timer.take() {
                clear_timeout(id);
            }
            s.host.wire_down();
            s.backoff.reset();
            s.url = Some(url.to_string());
        }
        let r = open_socket(&self.shared);
        flush(&self.shared);
        r
    }

    /// Close the connection and stop reconnecting.
    pub fn disconnect(&self) {
        {
            let mut s = self.shared.borrow_mut();
            s.url = None;
            if let Some(id) = s.reconnect_timer.take() {
                clear_timeout(id);
            }
            s.socket = None;
            s.host.wire_down();
        }
        flush(&self.shared);
    }

    /// Whether the WebSocket is open.
    #[wasm_bindgen(getter)]
    pub fn connected(&self) -> bool {
        self.shared.borrow().host.is_online()
    }

    /// Ask the network for a path to (and so the announce of) a destination.
    #[wasm_bindgen(js_name = requestPath)]
    pub fn request_path(&self, destination: &str) -> Result<(), JsError> {
        let dest = unhex(destination)?;
        self.shared.borrow_mut().host.request_path(&dest);
        flush(&self.shared);
        Ok(())
    }

    /// Whether the node holds a path to a destination.
    #[wasm_bindgen(js_name = hasPath)]
    pub fn has_path(&self, destination: &str) -> Result<bool, JsError> {
        Ok(self.shared.borrow().host.has_path(&unhex(destination)?))
    }

    /// Open a link to a destination whose announce the node has heard;
    /// returns the link id, hex, at once, and `linkEstablished` follows.
    /// Throws when the destination is unknown, after sending a path request:
    /// retry on its `announce` event.
    #[wasm_bindgen(js_name = openLink)]
    pub fn open_link(&self, destination: &str) -> Result<String, JsError> {
        let dest = unhex(destination)?;
        let r = self.shared.borrow_mut().host.open_link(&dest);
        flush(&self.shared);
        r.map(|l| hex(&l)).map_err(js_err)
    }

    /// Send bytes on an active link as a Channel message (reliable,
    /// ordered; the far side gets a `message` event). Throws `Busy` or
    /// `PacingDelay` when the window is full: retry later.
    pub fn send(&self, link: &str, data: &[u8]) -> Result<(), JsError> {
        let link = unhex(link)?;
        let r = self.shared.borrow_mut().host.send(&link, data);
        flush(&self.shared);
        r.map_err(js_err)
    }

    /// Close a link.
    #[wasm_bindgen(js_name = closeLink)]
    pub fn close_link(&self, link: &str) -> Result<(), JsError> {
        let link = unhex(link)?;
        self.shared.borrow_mut().host.close_link(&link);
        flush(&self.shared);
        Ok(())
    }

    /// Set the event handler: called with `{ type, ... }` for `connected`,
    /// `disconnected`, `announce`, `pathFound`, `linkEstablished`,
    /// `message`, `linkData`, `linkClosed` and `packet`. `null` clears it.
    #[wasm_bindgen(js_name = onEvent)]
    pub fn on_event(&self, callback: Option<Function>) {
        self.shared.borrow_mut().on_event = callback;
    }

    /// Feed one inbound frame as if it came off the socket (tests, and a
    /// page that carries frames some other way).
    #[wasm_bindgen(js_name = injectFrame)]
    pub fn inject_frame(&self, frame: &[u8]) {
        self.shared.borrow_mut().host.receive(frame);
        flush(&self.shared);
    }

    /// The crate version.
    pub fn version() -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }
}

impl Drop for WebNode {
    fn drop(&mut self) {
        let mut s = self.shared.borrow_mut();
        s.url = None;
        s.socket = None;
        s.tick_closure = None;
        s.reconnect_closure = None;
    }
}

/// Hex helpers for pages and tests: `toHex(Uint8Array)`.
#[wasm_bindgen(js_name = toHex)]
pub fn to_hex(bytes: &[u8]) -> String {
    hex(bytes)
}
