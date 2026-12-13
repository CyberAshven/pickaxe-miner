// What: <pickaxe-miner>, the browser miner as one HTML tag:
//   <script type="module" src="/pickaxe/element.js"></script>
//   <pickaxe-miner host-address="bitcoincash:q..." host-fee="2"></pickaxe-miner>
// Why: a site that does not want to write its own controls gets the address
// field, the work split, intensity, start and stop. It calls mine() (embed.ts)
// like any other page. Plain elements, no shadow DOM and no styles of its own,
// so the site's CSS applies and a strict Content-Security-Policy still works.
// Look here if: the tag shows the wrong split, or a site needs another event.
import { mine, workSplit, type Mining } from './embed.js';

function make<K extends keyof HTMLElementTagNameMap>(tag: K, props: Record<string, string | boolean> = {}, ...children: (Node | string)[]): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  Object.assign(node, props);
  node.append(...children);
  return node;
}

/** Attributes the tag reads when it is added to the page. */
export const ATTRIBUTES = ['network', 'token', 'address', 'host-address', 'host-fee', 'donation', 'intensity'] as const;

export function defineElement(name = 'pickaxe-miner') {
  if (customElements.get(name)) return;
  customElements.define(name, class extends HTMLElement {
    #mining: Mining | undefined;
    #built = false;

    #number(attribute: string, fallback: number) {
      const raw = this.getAttribute(attribute);
      return raw === null || raw.trim() === '' ? fallback : Number(raw);
    }
    #emit(type: string, detail: string) {
      this.dispatchEvent(new CustomEvent(`pickaxe-${type}`, { detail, bubbles: true }));
    }

    connectedCallback() {
      if (this.#built) return;
      this.#built = true;
      const network = this.getAttribute('network') || 'mainnet';
      const token = this.getAttribute('token') ?? '';
      const host = { address: this.getAttribute('host-address') ?? '', percent: this.#number('host-fee', 0) };
      const donationPercent = this.#number('donation', 0);
      const address = make('input', { name: 'address', required: true, autocomplete: 'off', spellcheck: false });
      let saved: string | null = null;
      try { saved = localStorage.getItem(`pickaxe.address.${network}`); } catch { /* sandboxed frame */ }
      address.value = this.getAttribute('address') ?? saved ?? '';
      const intensity = make('input', { type: 'range', min: '10', max: '100', step: '5', value: String(this.#number('intensity', 50)) });
      const intensityLabel = make('output', {}, `${intensity.value}%`);
      const split = make('p', { className: 'pickaxe-split' });
      const start = make('button', { type: 'submit', disabled: true }, 'Start mining');
      const stop = make('button', { type: 'button', disabled: true }, 'Stop');
      const status = make('p', { className: 'pickaxe-status', role: 'status' });
      status.setAttribute('aria-live', 'polite');
      const stats = make('pre', { className: 'pickaxe-stats' });
      const form = make('form', { className: 'pickaxe-miner' },
        make('label', {}, 'Payout address ', address),
        split,
        make('label', {}, 'Intensity ', intensity, intensityLabel),
        start, stop, status, stats);
      this.replaceChildren(form);

      const say = (text: string) => { status.textContent = text; this.#emit('status', text); };
      intensity.oninput = () => {
        intensityLabel.textContent = `${intensity.value}%`;
        this.#mining?.setIntensity(Number(intensity.value));
      };
      stop.onclick = () => this.#mining?.stop();
      // The visitor sees who gets which share of the work before starting.
      workSplit(network, host.percent, donationPercent, token)
        .then(text => { split.textContent = text; start.disabled = false; say('Ready'); })
        .catch(error => say(String(error)));
      form.onsubmit = async event => {
        event.preventDefault();
        if (this.#mining) return;
        address.disabled = true; start.disabled = true; stop.disabled = false;
        try {
          this.#mining = mine({
            network, token, address: address.value, host, donationPercent, intensity: Number(intensity.value),
            onStatus: say,
            onLog: text => this.#emit('log', text),
            onStats: text => { stats.textContent = text; this.#emit('stats', text); },
            onAddress: value => { address.value = value; },
          });
          await this.#mining.done;
        } catch (error) { say(String(error)); }
        finally {
          this.#mining = undefined;
          address.disabled = false; start.disabled = false; stop.disabled = true;
        }
      };
    }

    disconnectedCallback() { this.#mining?.stop(); }
  });
}

if (globalThis.customElements) defineElement();
