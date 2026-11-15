//! The page shim under wasm-bindgen-test: `WebNode` with its real timers,
//! clock and socket handling, against an in-page stand-in for `WebSocket`
//! (a hub that relays each binary message to every other socket on the
//! same URL, asynchronously, like a server would).
//!
//!   wasm-pack test --headless --firefox leviculum-web   (or --chrome)
#![cfg(all(target_arch = "wasm32", target_os = "unknown"))]

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Promise, Reflect, Uint8Array};
use leviculum_web::WebNode;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

#[wasm_bindgen(inline_js = r#"
export function install_fake_websocket() {
  if (globalThis.__levFakeHub) return;
  const hub = new Map();
  globalThis.__levFakeHub = hub;
  globalThis.__levRealWebSocket = globalThis.WebSocket;
  class FakeWebSocket {
    constructor(url) {
      this.url = url; this.readyState = 0; this.binaryType = 'blob';
      this.onopen = null; this.onmessage = null; this.onclose = null; this.onerror = null;
      if (url.startsWith('fake://refuse')) {
        setTimeout(() => { this.readyState = 3; this.onclose && this.onclose({}); }, 0);
        return;
      }
      if (!hub.has(url)) hub.set(url, new Set());
      hub.get(url).add(this);
      setTimeout(() => { this.readyState = 1; this.onopen && this.onopen({}); }, 0);
    }
    send(data) {
      if (this.readyState !== 1) throw new Error('not open');
      const bytes = new Uint8Array(data).slice();
      for (const peer of hub.get(this.url) || []) {
        if (peer === this) continue;
        setTimeout(() => {
          if (peer.readyState === 1 && peer.onmessage) peer.onmessage({ data: bytes.buffer });
        }, 0);
      }
    }
    close() {
      if (this.readyState === 3) return;
      this.readyState = 3;
      (hub.get(this.url) || new Set()).delete(this);
      setTimeout(() => { this.onclose && this.onclose({}); }, 0);
    }
  }
  FakeWebSocket.CONNECTING = 0; FakeWebSocket.OPEN = 1;
  FakeWebSocket.CLOSING = 2; FakeWebSocket.CLOSED = 3;
  globalThis.WebSocket = FakeWebSocket;
}
export function drop_peer_sockets(url) {
  for (const s of globalThis.__levFakeHub.get(url) || []) s.close();
}
"#)]
extern "C" {
    fn install_fake_websocket();
    fn drop_peer_sockets(url: &str);
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(cb: &js_sys::Function, ms: i32) -> i32;
}

async fn sleep(ms: i32) {
    let p = Promise::new(&mut |resolve, _| {
        set_timeout(&resolve, ms);
    });
    JsFuture::from(p).await.unwrap();
}

type Log = Rc<RefCell<Vec<JsValue>>>;

fn record(node: &WebNode) -> Log {
    let log: Log = Rc::default();
    let sink = log.clone();
    let cb = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| sink.borrow_mut().push(e));
    node.on_event(Some(
        cb.as_ref().unchecked_ref::<js_sys::Function>().clone(),
    ));
    cb.forget();
    log
}

fn field(e: &JsValue, k: &str) -> JsValue {
    Reflect::get(e, &k.into()).unwrap()
}

fn kind(e: &JsValue) -> String {
    field(e, "type").as_string().unwrap()
}

/// Wait until `pred` holds for some event in `log`, polling every 10 ms.
async fn wait_for(log: &Log, what: &str, pred: impl Fn(&JsValue) -> bool) -> JsValue {
    for _ in 0..500 {
        if let Some(e) = log.borrow().iter().find(|e| pred(e)) {
            return e.clone();
        }
        sleep(10).await;
    }
    panic!("timed out waiting for {what}");
}

#[wasm_bindgen_test]
fn a_secret_round_trips_through_the_constructor() {
    let a = WebNode::new(None).unwrap();
    let secret = a.identity_secret();
    assert_eq!(secret.len(), 64);
    let b = WebNode::new(Some(secret)).unwrap();
    assert_eq!(a.identity_hash(), b.identity_hash());
    assert_eq!(a.identity_hash().len(), 32);
    assert!(WebNode::new(Some(vec![0; 3])).is_err());
}

#[wasm_bindgen_test]
fn bad_hashes_and_unknown_destinations_throw() {
    let a = WebNode::new(None).unwrap();
    assert!(a.open_link("zz").is_err());
    assert!(a.open_link(&"0".repeat(32)).is_err(), "no announce heard");
    let d = a
        .register_destination("webtest", vec!["shim".into()], true)
        .unwrap();
    assert_eq!(d.len(), 32);
    assert!(a.announce(&d, None).is_ok());
    assert!(!a.connected());
}

#[wasm_bindgen_test]
async fn two_nodes_link_over_the_socket_shim() {
    install_fake_websocket();
    let url = "fake://hub/link";
    let a = WebNode::new(None).unwrap();
    let b = WebNode::new(None).unwrap();
    let a_log = record(&a);
    let b_log = record(&b);
    let dest = b
        .register_destination("webtest", vec!["echo".into()], true)
        .unwrap();
    a.connect(url).unwrap();
    b.connect(url).unwrap();
    wait_for(&a_log, "a connected", |e| kind(e) == "connected").await;
    wait_for(&b_log, "b connected", |e| kind(e) == "connected").await;
    assert!(a.connected() && b.connected());

    b.announce(&dest, Some(b"hi".to_vec())).unwrap();
    let ann = wait_for(&a_log, "b's announce", |e| {
        kind(e) == "announce" && field(e, "destination").as_string().as_deref() == Some(&dest)
    })
    .await;
    let app: Uint8Array = field(&ann, "appData").into();
    assert_eq!(app.to_vec(), b"hi");

    let link = a.open_link(&dest).unwrap();
    wait_for(&a_log, "a's link up", |e| {
        kind(e) == "linkEstablished" && field(e, "link").as_string().as_deref() == Some(&link)
    })
    .await;
    wait_for(&b_log, "b's link up", |e| kind(e) == "linkEstablished").await;

    a.send(&link, b"ping").unwrap();
    let msg = wait_for(&b_log, "ping at b", |e| kind(e) == "message").await;
    let data: Uint8Array = field(&msg, "data").into();
    assert_eq!(data.to_vec(), b"ping");

    b.send(&link, b"pong").unwrap();
    let msg = wait_for(&a_log, "pong at a", |e| kind(e) == "message").await;
    let data: Uint8Array = field(&msg, "data").into();
    assert_eq!(data.to_vec(), b"pong");

    a.close_link(&link).unwrap();
    wait_for(&b_log, "close at b", |e| kind(e) == "linkClosed").await;
    a.disconnect();
    b.disconnect();
}

#[wasm_bindgen_test]
async fn a_dropped_socket_reconnects() {
    install_fake_websocket();
    let url = "fake://hub/reconnect";
    let a = WebNode::new(None).unwrap();
    let log = record(&a);
    a.connect(url).unwrap();
    wait_for(&log, "connected", |e| kind(e) == "connected").await;
    drop_peer_sockets(url);
    wait_for(&log, "disconnected", |e| kind(e) == "disconnected").await;
    assert!(!a.connected());
    // First backoff is 0.5 to 1 s.
    let n = || {
        log.borrow()
            .iter()
            .filter(|e| kind(e) == "connected")
            .count()
    };
    for _ in 0..200 {
        if n() == 2 {
            break;
        }
        sleep(10).await;
    }
    assert_eq!(n(), 2, "reconnected after the backoff");
    assert!(a.connected());
    a.disconnect();
    assert!(!a.connected());
}

#[wasm_bindgen_test]
async fn a_refused_server_keeps_retrying_without_events() {
    install_fake_websocket();
    let a = WebNode::new(None).unwrap();
    let log = record(&a);
    a.connect("fake://refuse").unwrap();
    sleep(50).await;
    assert!(log.borrow().is_empty(), "never up, so never down");
    a.disconnect();
}
