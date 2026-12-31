// Chrome (DevTools protocol) and Firefox (WebDriver BiDi) without any package: Node 22 has a
// WebSocket of its own. Both give pages with the same functions: open, run, picture, close.
import { spawn } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const first = (...paths) => paths.find((p) => p && existsSync(p));
const CHROME = () => first(process.env.CHROME, '/usr/bin/google-chrome', '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome');
const FIREFOX = () => first(process.env.FIREFOX, '/usr/bin/firefox', '/Applications/Firefox.app/Contents/MacOS/firefox');

// The page's own connections, so that a test can read their statistics.
const KEEP_CONNECTIONS = `(() => { const P = window.RTCPeerConnection; window.__pcs = [];
  window.RTCPeerConnection = class extends P { constructor(...a) { super(...a); window.__pcs.push(this); } }; })()`;

/** A JSON connection where every message has an id and gets an answer. */
async function connect(url) {
  const ws = new WebSocket(url);
  await new Promise((ok, no) => { ws.onopen = ok; ws.onerror = () => no(new Error(`no connection to the browser at ${url}`)); });
  let id = 0;
  const open = new Map();
  ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.id && open.has(d.id)) { open.get(d.id)(d); open.delete(d.id); } };
  return {
    close: () => ws.close(),
    async send(method, params = {}, extra = {}) {
      const n = ++id;
      const answer = new Promise((ok, no) => {
        const t = setTimeout(() => { open.delete(n); no(new Error(`the browser did not answer ${method} in 20 s`)); }, 20_000);
        open.set(n, (d) => { clearTimeout(t); ok(d); });
      });
      ws.send(JSON.stringify({ id: n, method, params, ...extra }));
      const d = await answer;
      if (d.error) throw new Error(`${method}: ${d.error.message ?? d.message ?? d.error}`);
      return d.result;
    },
  };
}

const START_WITHIN = 90;   // seconds. A busy machine once needed more than 20 for Chrome
async function until(what, seconds, look) {
  for (let i = 0; i < seconds * 5; i++) { const v = await look(); if (v) return v; await sleep(200); }
  throw new Error(`${what} did not come within ${seconds} s`);
}

/** Ends a browser and removes its profile. */
function closer(child, dir) {
  return async () => {
    const gone = new Promise((r) => child.once('exit', r));
    if (child.exitCode === null) { child.kill('SIGTERM'); await Promise.race([gone, sleep(3000).then(() => child.kill('SIGKILL'))]); }
    try { rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); } catch { /* a temporary folder */ }
  };
}

export async function chrome() {
  const program = CHROME();
  if (!program) throw new Error('Chrome is not installed (set CHROME=<path>)');
  const dir = mkdtempSync(join(tmpdir(), 'stream-test-chrome-'));
  const child = spawn(program, ['--headless=new', `--user-data-dir=${dir}`, '--remote-debugging-port=0', '--no-first-run', '--mute-audio',
    '--autoplay-policy=no-user-gesture-required', '--use-fake-ui-for-media-stream', '--use-fake-device-for-media-stream',
    '--ignore-certificate-errors', '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows',
    '--window-size=1000,700', ...(process.env.CI ? ['--no-sandbox'] : []), 'about:blank'], { stdio: 'ignore' });
  const close = closer(child, dir);
  try {
    const port = join(dir, 'DevToolsActivePort');
    const [p, path] = (await until('Chrome', START_WITHIN, () => existsSync(port) && readFileSync(port, 'utf8').includes('/') && readFileSync(port, 'utf8'))).trim().split('\n');
    const c = await connect(`ws://127.0.0.1:${p}${path}`);
    // Each page in a window of its own: Chrome does not load a video in a tab that is not in front.
    const page = async () => {
      const { targetId } = await c.send('Target.createTarget', { url: 'about:blank', newWindow: true });
      const { sessionId } = await c.send('Target.attachToTarget', { targetId, flatten: true });
      const on = (m, q) => c.send(m, q, { sessionId });
      await on('Page.enable');
      await on('Page.addScriptToEvaluateOnNewDocument', { source: KEEP_CONNECTIONS });
      return {
        open: (url) => on('Page.navigate', { url }),
        async run(code) {
          const r = await on('Runtime.evaluate', { expression: code, awaitPromise: true, returnByValue: true, userGesture: true });
          if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
          return r.result.value;
        },
        picture: async () => Buffer.from((await on('Page.captureScreenshot')).data, 'base64'),
        close: () => c.send('Target.closeTarget', { targetId }),
      };
    };
    return { name: 'Chrome', page, close: async () => { c.close(); await close(); } };
  } catch (e) { await close(); throw e; }
}

export async function firefox() {
  const program = FIREFOX();
  if (!program) throw new Error('Firefox is not installed (set FIREFOX=<path>)');
  const dir = mkdtempSync(join(tmpdir(), 'stream-test-firefox-'));
  const prefs = { 'media.autoplay.default': 0, 'media.autoplay.blocking_policy': 0, 'browser.shell.checkDefaultBrowser': false,
    'datareporting.policy.dataSubmissionEnabled': false, 'app.update.enabled': false, 'media.volume_scale': '0.0', 'media.gmp-manager.updateEnabled': true };
  writeFileSync(join(dir, 'user.js'), Object.entries(prefs).map(([k, v]) => `user_pref(${JSON.stringify(k)}, ${JSON.stringify(v)});`).join('\n'));
  const child = spawn(program, ['--headless', '--no-remote', '--profile', dir, '--remote-debugging-port', '0', '--width', '1000', '--height', '700', 'about:blank'], { stdio: ['ignore', 'pipe', 'pipe'] });
  let said = '';
  child.stdout.on('data', (d) => (said += d));
  child.stderr.on('data', (d) => (said += d));
  const close = closer(child, dir);
  try {
    const [, url] = await until('Firefox', START_WITHIN, () => said.match(/WebDriver BiDi listening on (ws:\/\/\S+)/));
    const c = await connect(`${url}/session`);
    await c.send('session.new', { capabilities: { alwaysMatch: { acceptInsecureCerts: true } } });
    await c.send('script.addPreloadScript', { functionDeclaration: `() => { ${KEEP_CONNECTIONS} }` });
    const page = async () => {
      const { context } = await c.send('browsingContext.create', { type: 'tab' });
      return {
        open: (u) => c.send('browsingContext.navigate', { context, url: u, wait: 'interactive' }),
        async run(code) {
          const r = await c.send('script.evaluate', { expression: code, target: { context }, awaitPromise: true, userActivation: true });
          if (r.type === 'exception') throw new Error(r.exceptionDetails.text);
          return r.result.value;
        },
        picture: async () => Buffer.from((await c.send('browsingContext.captureScreenshot', { context })).data, 'base64'),
        close: () => c.send('browsingContext.close', { context }),
      };
    };
    return { name: 'Firefox', page, close: async () => { c.close(); await close(); } };
  } catch (e) { await close(); throw e; }
}

/** Whether the browser can receive H.264, the format of OBS. */
const canH264 = `(async () => { const p = new RTCPeerConnection(); p.addTransceiver('video', { direction: 'recvonly' });
  const { sdp } = await p.createOffer(); p.close(); return sdp.includes('H264/90000'); })()`;

/**
 * Waits until the browser can receive H.264. Firefox on Linux and Windows does not bring it along:
 * it fetches the part from the network about a minute after its first start.
 */
export async function hasH264(browser, seconds) {
  const page = await browser.page();
  try { await page.open('about:blank'); await until(`H.264 in ${browser.name}`, seconds, () => page.run(canH264)); } finally { await page.close(); }
}
