//! End to end (#109 item 5, browser half): a `WebNode` in a headless browser
//! links to a leviculum-std node through that node's WebSocket server.
//!
//! Gated: it runs only when the build is given the server, at compile time,
//! because a wasm test has no environment of its own:
//!
//! ```sh
//! LEVICULUM_WEB_E2E_URL=ws://127.0.0.1:4243 \
//! LEVICULUM_WEB_E2E_DEST=<32 hex digits> \
//! LEVICULUM_WEB_E2E_ECHO=1 \
//!   wasm-pack test --headless --firefox leviculum-web --test e2e_std
//! ```
//!
//! - `URL`: the std node's `WebSocketServerInterface`.
//! - `DEST`: a destination on the std node that accepts links and announces
//!   (on start, or in answer to a path request).
//! - `ECHO` (optional): the std side sends every Channel message it gets on
//!   a link back on the same link; the test then waits for its echo.
//!
//! Without `URL` and `DEST` the test passes at once and says it skipped.
#![cfg(all(target_arch = "wasm32", target_os = "unknown"))]

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Promise, Reflect, Uint8Array};
use leviculum_web::WebNode;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

const URL: Option<&str> = option_env!("LEVICULUM_WEB_E2E_URL");
const DEST: Option<&str> = option_env!("LEVICULUM_WEB_E2E_DEST");
const ECHO: Option<&str> = option_env!("LEVICULUM_WEB_E2E_ECHO");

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

fn kind(e: &JsValue) -> String {
    Reflect::get(e, &"type".into())
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default()
}

fn field(e: &JsValue, k: &str) -> JsValue {
    Reflect::get(e, &k.into()).unwrap()
}

async fn wait_for(
    log: &Rc<RefCell<Vec<JsValue>>>,
    what: &str,
    secs: u32,
    pred: impl Fn(&JsValue) -> bool,
) -> JsValue {
    for _ in 0..secs * 20 {
        if let Some(e) = log.borrow().iter().find(|e| pred(e)) {
            return e.clone();
        }
        sleep(50).await;
    }
    panic!("timed out after {secs} s waiting for {what}");
}

#[wasm_bindgen_test]
async fn a_browser_node_links_to_a_std_node_over_websocket() {
    let (Some(url), Some(dest)) = (URL, DEST) else {
        console_log!("e2e_std skipped: LEVICULUM_WEB_E2E_URL and _DEST not set at build time");
        return;
    };
    let node = WebNode::new(None).unwrap();
    let log: Rc<RefCell<Vec<JsValue>>> = Rc::default();
    let sink = log.clone();
    let cb = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| sink.borrow_mut().push(e));
    node.on_event(Some(
        cb.as_ref().unchecked_ref::<js_sys::Function>().clone(),
    ));
    cb.forget();

    node.connect(url).unwrap();
    wait_for(&log, "the socket to open", 10, |e| kind(e) == "connected").await;

    // Learn the std destination's key: its announce, asked for if need be.
    node.request_path(dest).unwrap();
    wait_for(&log, "the std destination's announce", 15, |e| {
        kind(e) == "announce" && field(e, "destination").as_string().as_deref() == Some(dest)
    })
    .await;

    let link = node.open_link(dest).unwrap();
    wait_for(&log, "the link to come up", 15, |e| {
        kind(e) == "linkEstablished" && field(e, "link").as_string().as_deref() == Some(&link)
    })
    .await;

    node.send(&link, b"ping from the browser").unwrap();
    if ECHO.is_some() {
        let echo = wait_for(&log, "the echo", 15, |e| kind(e) == "message").await;
        let data: Uint8Array = field(&echo, "data").into();
        assert_eq!(data.to_vec(), b"ping from the browser");
    }
    node.close_link(&link).unwrap();
    node.disconnect();
}
