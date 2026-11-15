// The example page's script: one WebNode, its identity kept in
// localStorage, events written to the log.
import init, { WebNode, toHex } from './pkg/leviculum_web.js';

const $ = (id) => document.getElementById(id);
const log = (line) => {
  $('log').textContent += `${new Date().toISOString().slice(11, 23)} ${line}\n`;
  $('log').scrollTop = $('log').scrollHeight;
};

await init();

// Persistence is the page's job: the node hands out its secret, the page
// keeps it. localStorage is enough for an example; a real page might use
// IndexedDB or a passkey-wrapped blob.
let secret = null;
try {
  const kept = localStorage.getItem('leviculum-web-secret');
  if (kept) secret = Uint8Array.from(kept.match(/../g).map((h) => parseInt(h, 16)));
} catch (_) { /* storage unavailable */ }
const node = new WebNode(secret);
try { localStorage.setItem('leviculum-web-secret', toHex(node.identitySecret())); } catch (_) {}

const dest = node.registerDestination('leviculum', ['web', 'example'], true);
$('ident').textContent = node.identityHash();
$('dest').textContent = dest;

let link = null;
const decoder = new TextDecoder();
node.onEvent((e) => {
  switch (e.type) {
    case 'connected':
      log('connected');
      node.announce(dest, new TextEncoder().encode('leviculum web example'));
      break;
    case 'announce':
      log(`announce ${e.destination} hops=${e.hops} "${decoder.decode(e.appData)}"`);
      break;
    case 'linkEstablished':
      link = e.link;
      $('send').disabled = false;
      log(`link ${e.link} up (${e.initiator ? 'ours' : 'inbound'})`);
      break;
    case 'message':
    case 'linkData':
      log(`${e.link.slice(0, 8)}: ${decoder.decode(e.data)}`);
      break;
    case 'linkClosed':
      if (e.link === link) { link = null; $('send').disabled = true; }
      log(`link ${e.link} closed: ${e.reason}`);
      break;
    default:
      log(e.type);
  }
});

$('connect').onclick = () => node.connect($('url').value);
$('link').onclick = () => {
  const peer = $('peer').value.trim();
  try { log(`opening link ${node.openLink(peer)}`); } catch (err) { log(String(err)); }
};
$('send').onclick = () => {
  try { node.send(link, new TextEncoder().encode($('msg').value)); } catch (err) { log(String(err)); }
};
