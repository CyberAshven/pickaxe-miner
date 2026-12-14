import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { buildModule } from './test-build.mjs';

const { checkIntensity, parseConfig, mine } = await buildModule('embed.js');
const element = await buildModule('element.js');

test('intensity is a whole percent from 10 to 100', () => {
  for (const ok of [10, 11, 50, 99, 100]) assert.equal(checkIntensity(ok), ok);
  for (const bad of [9, 101, 0, -10, 50.5, NaN, Infinity]) assert.throws(() => checkIntensity(bad), RangeError);
});

test('mine refuses a bad intensity before any work', () => {
  assert.throws(() => mine({ address: 'x', intensity: 9 }), RangeError);
  assert.throws(() => mine({ address: 'x', intensity: 101 }), RangeError);
});

test('mine reports an unsupported environment through done', async () => {
  // Node has no secure context or WebGPU, as an old browser would not.
  const mining = mine({ address: 'x' });
  await assert.rejects(mining.done, /HTTPS or localhost/);
  mining.stop();
  assert.throws(() => mining.setIntensity(101), RangeError);
});

test('the engine configuration is checked', () => {
  const good = { version: '1', tokens: ['PHOTON'], endpoints: ['wss://a'], scriptHash: 'ab', tableSha256: 'cd' };
  assert.deepEqual(parseConfig(JSON.stringify(good)), good);
  for (const key of Object.keys(good)) {
    assert.throws(() => parseConfig(JSON.stringify({ ...good, [key]: 7 })), /Invalid shared engine configuration/);
  }
  assert.throws(() => parseConfig(JSON.stringify({ ...good, endpoints: ['wss://a', 1] })), /Invalid/);
});

test('the tag only defines itself where custom elements exist', () => {
  assert.equal(typeof element.defineElement, 'function');
  assert.deepEqual([...element.ATTRIBUTES], ['network', 'token', 'address', 'host-address', 'host-fee', 'donation', 'intensity']);
});

test('the page and the tag start mining through mine()', () => {
  for (const file of ['app.ts', 'element.ts']) {
    const source = readFileSync(new URL(`./${file}`, import.meta.url), 'utf8');
    assert.match(source, /\bmine\(\{/);
    assert.equal(source.includes('runMiner'), false, `${file} must not bypass mine()`);
  }
});
