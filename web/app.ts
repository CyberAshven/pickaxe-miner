// Browser miner page. Mining runs in the Rust WebAssembly module
// (src/browser.rs) on browser WebGPU. This file is the page; the session
// is mine (embed.ts), the same call another site makes without this HTML.
// See docs/embedding.md.
import { unsupportedReason } from './platform.js';
import { config, load, mine, type BrowserConfig, type Mining } from './embed.js';

function element<T extends HTMLElement>(id: string, type: { new(): T }): T {
  const value = document.getElementById(id);
  if (!(value instanceof type)) throw new Error(`Missing interface element: ${id}`);
  return value;
}
const elements = {
  network: element('network', HTMLSelectElement), token: element('token', HTMLSelectElement),
  address: element('address', HTMLInputElement), endpoints: element('endpoints', HTMLInputElement),
  intensity: element('intensity', HTMLInputElement), intensityLabel: element('intensityLabel', HTMLOutputElement),
  setup: element('setup', HTMLFormElement), start: element('start', HTMLButtonElement), stop: element('stop', HTMLButtonElement),
  status: element('status', HTMLParagraphElement), events: element('events', HTMLPreElement), stats: element('stats', HTMLPreElement),
};
const $ = <K extends keyof typeof elements>(id: K): typeof elements[K] => elements[id];
const status = (text: string) => {
  if ($('status').textContent !== text) $('status').textContent = text;
};
const log = (text: string) => { $('events').textContent = `${text}\n${$('events').textContent}`.split('\n').slice(0, 16).join('\n'); };
let mining: Mining | undefined;
let ready = false;
let settings: BrowserConfig;
async function networkChanged() {
  settings = await config($('network').value);
  $('token').replaceChildren(...settings.tokens.map(token => new Option(token, token)));
  $('address').value = localStorage.getItem(`pickaxe.address.${$('network').value}`) || '';
}
$('network').onchange = () => { networkChanged().catch(error => status(String(error))); };
const showIntensity = () => { $('intensityLabel').textContent = `${$('intensity').value}%`; };
$('intensity').oninput = () => { showIntensity(); mining?.setIntensity(Number($('intensity').value)); };
showIntensity();
$('stop').onclick = () => mining?.stop();

$('setup').onsubmit = async event => {
  event.preventDefault();
  if (!ready || mining) return;
  const typed = $('endpoints').value.trim();
  const settingsInputs = $('setup').querySelectorAll<HTMLInputElement | HTMLSelectElement>('input:not([type=range]),select');
  settingsInputs.forEach(input => { input.disabled = true; });
  $('start').disabled = true;
  $('stop').disabled = false;
  try {
    mining = mine({
      network: $('network').value,
      token: $('token').value,
      address: $('address').value,
      endpoints: typed ? typed.split(',').map(s => s.trim()) : settings.endpoints,
      intensity: Number($('intensity').value),
      onStatus: status,
      onLog: log,
      onStats: text => { $('stats').textContent = text; },
      onAddress: value => { $('address').value = value; },
    });
    await mining.done;
  } catch (error) { status(String(error)); }
  finally {
    mining = undefined;
    settingsInputs.forEach(input => { input.disabled = false; });
    $('start').disabled = false;
    $('stop').disabled = true;
  }
};
const unsupported = unsupportedReason();
if (unsupported) { $('start').disabled = true; status(unsupported); }
else {
  try { await load(); await networkChanged(); ready = true; status('Ready'); }
  catch (error) { $('start').disabled = true; status(`Could not load shared Rust engine: ${error}`); }
}
