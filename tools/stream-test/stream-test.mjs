// Plays real streams through a real MatrixMedia server and watches them in real browsers.
//
//   node tools/stream-test/stream-test.mjs [--image IMAGE] [--viewer DIR] [--core FILE] [--fakestripe FILE]
//     [--switch FILE] [--repeat N] [--out DIR]
//   node tools/stream-test/stream-test.mjs --server https://matrix.DOMAIN --whip URL --network NAME
//
// It starts the all-in-one image, or takes a server that runs on this machine already, makes two accounts and goes live twice: like a phone (Chrome's
// test camera, VP8, published the way the apps do) and like OBS (ffmpeg, H.264, with a stream key
// over WHIP). Chrome and Firefox open the viewer page of both through a share link. Then both
// streams are recorded and ended, and the MP4s are played.
//
// Needs Node 22, Docker, Chrome and Firefox. Exit code 0: everything was seen and heard.
import { spawn, spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import { networkInterfaces } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { chrome, firefox, hasH264, sleep } from './browsers.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../..');
const { values: opt } = parseArgs({ options: {
  image: { type: 'string', default: 'ghcr.io/matrixmedia-project/matrixmedia-allinone:dev' },
  viewer: { type: 'string' },                 // a built mm-viewer to use instead of the image's own
  core: { type: 'string' },                   // the same for the programs: mm-server,
  fakestripe: { type: 'string' },             // mm-fakestripe
  switch: { type: 'string' },                 // and mm-switch, built for Linux
  repeat: { type: 'string', default: '1' },   // so many times, each on a new server; stops at the first failure
  out: { type: 'string', default: 'stream-test-out' },
  // A server that runs already, set up by the installer, instead of a new one from the image. Its
  // certificate may be self-signed. The image is then only the place the OBS stream comes from.
  server: { type: 'string' },                 // its address, with open sign-up
  whip: { type: 'string' },                   // where OBS streams to, as seen from
  network: { type: 'string', default: 'host' }, // this Docker network
  'live-only': { type: 'boolean', default: false }, // go live both ways and end it, nobody watches or records
} });
const PORT = 18008;
const BASE = opt.server?.replace(/\/$/, '') ?? `http://127.0.0.1:${PORT}`;
const WHIP = opt.whip ?? 'http://127.0.0.1:8008/_mm/switch/whip';
if (opt.server) process.env.NODE_TLS_REJECT_UNAUTHORIZED = '0';
// The media goes to an address of the network, as for a real viewer: browsers leave 127.0.0.1 out
// of their own accord. The pages stay on 127.0.0.1, where a camera is allowed without HTTPS.
const MEDIA = Object.entries(networkInterfaces()).filter(([name]) => /^(en|eth|wl)/.test(name)).flatMap(([, a]) => a).find((a) => a.family === 'IPv4' && !a.internal)?.address ?? '127.0.0.1';
const VIEW_WITHIN = 15;   // seconds until a viewer has to see and hear the stream
const RECORD_FOR = 10;    // seconds
const LONGEST_HOLE = 2;   // seconds a recording may stand still. Up to 1.3 s was seen in good runs; it is printed
const NAME = `mm-stream-test-${process.pid}`;
const tag = 'mm-stream-test:local';
const secrets = new Set();
const hide = (s) => [...secrets].reduce((t, k) => t.replaceAll(k, '<secret>'), String(s)).replace(/([?&]sig=)[^&\s"]+/g, '$1<secret>');

const began = Date.now();
let failures = 0;
const say = (s) => console.log(`${((Date.now() - began) / 1000).toFixed(0).padStart(4)}s  ${hide(s)}`);
/** One line of the result. A failure does not stop the others, so that one run shows all that is broken. */
async function check(what, f) {
  const t = Date.now();
  try { const r = await f(); say(`ok      ${what}${r ? `: ${r}` : ''} (${((Date.now() - t) / 1000).toFixed(1)} s)`); return true; }
  catch (e) { failures++; say(`FAILED  ${what}: ${e.message}`); return false; }
}
const fail = (m) => { throw new Error(m); };
const docker = (...a) => { const r = spawnSync('docker', a, { encoding: 'utf8', maxBuffer: 1e8 }); if (r.status) fail(`docker ${a[0]}: ${(r.stderr || r.stdout).trim().split('\n').slice(-3).join(' ')}`); return r.stdout.trim(); };

async function call(method, path, body, token) {
  const r = await fetch(BASE + path, { method, signal: AbortSignal.timeout(20_000), body: body && JSON.stringify(body),
    headers: { 'content-type': 'application/json', ...(token && { authorization: `Bearer ${token}` }) } });
  const text = await r.text();
  if (!r.ok) fail(`${method} ${path.split('?')[0]} answered ${r.status} ${text.slice(0, 200)}`);
  return text ? JSON.parse(text) : {};
}
const client = (method, path, body, who) => call(method, `/_mm/client/v1${path}`, body, who.token);
async function until(what, seconds, look) {
  let last;
  for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(500)) { last = await look(); if (last?.done) return last.done; }
  fail(`${what} not within ${seconds} s${last?.state ? ` (${last.state})` : ''}`);
}

async function account(name, mark) {
  const username = name + mark;
  const password = randomBytes(12).toString('hex');
  secrets.add(password);
  const a = await call('POST', '/mm/v1/register', { username, password, tos_version: 'v1', website: '' });
  secrets.add(a.access_token);
  const room = await call('POST', '/_matrix/client/v3/createRoom', { preset: 'private_chat', name: username }, a.access_token);
  return { name, token: a.access_token, room: room.room_id };
}

// Runs in the page: Chrome publishes its test camera as the apps do, in one offer, VP8 and Opus.
const publish = async ({ url, id, token }) => {
  const media = await navigator.mediaDevices.getUserMedia({ audio: true, video: { width: 1280, height: 720, frameRate: 25 } });
  const pc = (window.publisher = new RTCPeerConnection());
  for (const track of media.getTracks()) {
    const t = pc.addTransceiver(track, { direction: 'sendonly' });
    const want = track.kind === 'video' ? 'video/vp8' : 'audio/opus';
    t.setCodecPreferences(RTCRtpSender.getCapabilities(track.kind).codecs.filter((c) => c.mimeType.toLowerCase() === want));
  }
  await pc.setLocalDescription();
  if (pc.iceGatheringState !== 'complete') await new Promise((r) => { pc.onicegatheringstatechange = () => pc.iceGatheringState === 'complete' && r(); setTimeout(r, 3000); });
  const r = await fetch(`${url}/api/publish/offer`, { method: 'POST', headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` },
    body: JSON.stringify({ id, offer: { type: 'offer', sdp: pc.localDescription.sdp } }) });
  if (!r.ok) return `the media server answered ${r.status} ${(await r.text()).slice(0, 200)}`;
  await pc.setRemoteDescription((await r.json()).answer);
  for (let i = 0; i < 50 && pc.connectionState !== 'connected'; i++) await new Promise((x) => setTimeout(x, 200));
  // What the camera sends, so that a hole in the recording can be told from a pause of the sender.
  window.sent = [];
  let count = -1;
  setInterval(async () => {
    for (const s of (await pc.getStats()).values()) if (s.type === 'outbound-rtp' && s.kind === 'video' && s.framesSent !== count) { count = s.framesSent; window.sent.push([Date.now(), count]); }
  }, 50);
  return pc.connectionState;
};

// Runs in the page: what the viewer has decoded so far, and a small fingerprint of the picture it shows.
const look = async () => {
  const o = { frames: 0, sound: 0, codec: '', size: '', light: 0, print: 0 };
  for (const pc of window.__pcs ?? []) {
    if (pc.connectionState === 'closed') continue;
    const all = [...(await pc.getStats()).values()];
    for (const s of all) {
      if (s.type !== 'inbound-rtp') continue;
      if (s.kind === 'video' && s.framesDecoded) { o.frames += s.framesDecoded; o.codec = all.find((c) => c.id === s.codecId)?.mimeType ?? ''; }
      if (s.kind === 'audio') o.sound += s.totalAudioEnergy ?? s.audioLevel ?? 0;
    }
  }
  const v = [...document.querySelectorAll('video')].find((x) => x.videoWidth);
  if (v) {
    const c = document.createElement('canvas'); c.width = 64; c.height = 36;
    const g = c.getContext('2d'); g.drawImage(v, 0, 0, 64, 36);
    const d = g.getImageData(0, 0, 64, 36).data;
    for (let i = 0; i < d.length; i += 4) { o.print = (o.print * 31 + d[i] + d[i + 1] * 3 + d[i + 2] * 7) >>> 0; o.light += (d[i] + d[i + 1] + d[i + 2]) / 3; }
    o.light = Math.round(o.light / (64 * 36)); o.size = `${v.videoWidth}x${v.videoHeight}`;
  }
  return JSON.stringify(o);
};
// Runs in the page: the state of its connections and what it has asked the server for, for a failure.
const connections = () => {
  const pcs = (window.__pcs ?? []).map((p) => `${p.connectionState}/${p.iceGatheringState} with ${p.getConfiguration().iceServers.flatMap((s) => s.urls).join(' ') || 'no ICE server'}`);
  const asked = performance.getEntriesByType('resource').filter((e) => e.initiatorType === 'fetch').slice(-12)
    .map((e) => `${new URL(e.name).pathname.replace(/[0-9a-f]{8}-[0-9a-f-]{27}/g, 'ID')} at ${(e.startTime / 1000).toFixed(1)} s for ${(e.duration / 1000).toFixed(1)} s: ${e.responseStatus}`);
  return `${pcs.join('; ') || 'none'}. It asked for ${asked.join(', ') || 'nothing'}; now ${(performance.now() / 1000).toFixed(1)} s`;
};
const inPage = (f, arg) => `(${f})(${arg === undefined ? '' : JSON.stringify(arg)})`;

/** Passes only when pictures are decoded, the picture on the page really changes, and there is sound. */
async function watches(page) {
  const now = async () => JSON.parse(await page.run(inPage(look)));
  let a, b, why = 'nothing arrived';
  for (const end = Date.now() + VIEW_WITHIN * 1000; Date.now() < end;) {
    a = await now(); await sleep(2000); b = await now();
    const n = b.frames - a.frames;
    why = n < 15 ? `only ${n} pictures in 2 s` : !b.size || b.light < 5 ? `${n} pictures decoded, but the page is black` : b.print === a.print ? 'the picture stands still' : b.sound <= a.sound ? 'no sound' : '';
    if (!why) return `${n} pictures in 2 s, ${b.size} ${b.codec}, with sound`;
  }
  const page_says = (await page.run('document.body.innerText')).replace(/\s+/g, ' ').slice(0, 160);
  fail(`${why}. The page says: ${page_says}. Its connections: ${await page.run(inPage(connections))}`);
}

// Runs in the page: plays a recording's MP4.
const play = async (url) => {
  const v = document.createElement('video'); v.muted = true; v.src = url; document.body.append(v);
  await Promise.race([v.play().catch((e) => { throw new Error(`cannot be played: ${e.message}`); }), new Promise((_, no) => setTimeout(() => no(new Error('did not start within 10 s')), 10_000))]);
  await new Promise((r) => setTimeout(r, 2000));
  return JSON.stringify({ at: v.currentTime, long: v.duration, wide: v.videoWidth, sound: v.webkitAudioDecodedByteCount, pictures: v.getVideoPlaybackQuality().totalVideoFrames });
};

/** How many pictures a recording has, and the longest time between two of them. */
function pictureTimes(file) {
  const t = docker('run', '--rm', '-v', `${dirname(file)}:/recordings:ro`, '--entrypoint', 'ffprobe', tag, '-v', 'error', '-select_streams', 'v:0', '-show_entries', 'packet=pts_time', '-of', 'csv=p=0', `/recordings/${basename(file)}`)
    .split('\n').map(parseFloat).filter(Number.isFinite).sort((a, b) => a - b);
  return { pictures: t.length, hole: Math.max(0, ...t.slice(1).map((x, i) => x - t[i])) };
}

async function once(image, n, browsers) {
  const out = join(resolve(opt.out), String(n));
  mkdirSync(out, { recursive: true });
  const before = failures, views = [], pages = [];
  const page_of = async (b) => { const p = await b.page(); pages.push(p); return p; };
  if (opt.server) docker('run', '-d', '--name', NAME, '--network', opt.network, '--entrypoint', 'sleep', image, 'infinity');
  else docker('run', '-d', '--name', NAME, '-p', `127.0.0.1:${PORT}:8008`, '-p', `${MEDIA}:50100:50100/udp`,
    '-e', `MM_PUBLIC_HOST=${MEDIA}`, '-e', `MM_PUBLIC_URL=${BASE}`,
    ...Object.entries({ viewer: '/usr/share/matrixmedia/web/viewer', core: '/usr/local/bin/matrixmedia', fakestripe: '/usr/local/bin/mm-fakestripe', switch: '/usr/local/bin/mm-switch' })
      .flatMap(([part, place]) => (opt[part] ? ['-v', `${resolve(opt[part])}:${place}:ro`] : [])), image);
  try {
    const up = await check(opt.server ? 'the server answers' : 'the server starts', async () => { await until('healthy', 90, async () => {
      if (opt.server) { const r = await fetch(`${BASE}/_matrix/client/versions`).catch((e) => ({ status: e.cause?.code ?? e.message })); return { done: r.status === 200, state: r.status }; }
      const s = docker('inspect', '-f', '{{.State.Health.Status}}', NAME); return { done: s === 'healthy', state: s };
    }); });
    if (!up) return;
    const [c] = browsers;
    // On a server that stays, the names of the run before are taken.
    const mark = opt.server ? randomBytes(3).toString('hex') : '';
    const [phone, obs] = await Promise.all([account('phone', mark), account('obs', mark)]);

    await check('go live like a phone', async () => {
      const s = await client('POST', '/streams', { room_id: phone.room, media_type: 'video', title: 'Like a phone' }, phone);
      secrets.add(s.switch_publisher_token);
      const page = await page_of(c);
      await page.open(`${BASE}/_mm/viewer/`); await sleep(500);
      const state = await page.run(inPage(publish, { url: s.switch_url, id: s.switch_source_id, token: s.switch_publisher_token }));
      if (state !== 'connected') fail(`the connection is "${state}"`);
      phone.stream = s.stream_id; phone.page = page;
    });
    await check('go live like OBS', async () => {
      const key = Object.values(await client('POST', '/creator/me/ingest-key', { default_room_id: obs.room }, obs)).find((v) => /^mm_live_[0-9a-f]{64}$/.test(v)) ?? fail('no stream key in the answer');
      secrets.add(key);
      docker('exec', '-d', '-e', `MM_KEY=${key}`, '-e', `MM_WHIP_URL=${WHIP}`, '-e', 'IDLE_TIMEOUT=5', NAME, 'sh', '-c', 'plugin-whip-gateway >/tmp/gateway.log 2>&1');
      docker('exec', '-d', NAME, 'sh', '-c', 'whip-feed test >/tmp/feed.log 2>&1');
      obs.stream = await until('live', 20, async () => {
        const r = await client('GET', `/rooms/${encodeURIComponent(obs.room)}/streams`, undefined, obs);
        return { done: (Array.isArray(r) ? r : r.streams ?? []).find((s) => s.status === 'active')?.id, state: `the encoder says: ${docker('exec', NAME, 'tail', '-n', '1', '/tmp/gateway.log')}` };
      });
    });

    const live = [phone, obs].filter((h) => h.stream);
    if (opt['live-only']) return void await Promise.all(live.map((h) => check(`end the ${h.name} stream`, () => client('POST', `/streams/${h.stream}/end`, {}, h).then(() => ''))));
    await Promise.all(live.map(async (h) => {
      const g = await client('POST', `/streams/${h.stream}/share-grants`, { link_access: 'public', share_type: 'SHARE_FOR_ALL_FREE' }, h);
      h.grant = g.grant_id ?? g.id;
    }));
    await Promise.all(live.flatMap((h) => browsers.map(async (b) => {
      const page = await page_of(b), v = { page, name: `${b.name.toLowerCase()}-${h.name}` };
      views.push(v);
      await check(`${b.name} shows the ${h.name} stream`, async () => { await page.open(`${BASE}/_mm/viewer/watch/${h.stream}?grant=${h.grant}`); return watches(page); });
      writeFileSync(join(out, `${v.name}.png`), await page.picture());
    })));

    const recorded = [];
    await Promise.all(live.map((h) => check(`record the ${h.name} stream`, async () => { await client('POST', `/streams/${h.stream}/record`, {}, h); recorded.push(h); })));
    const from = Date.now();
    if (recorded.length) await sleep(RECORD_FOR * 1000);
    if (phone.stream) {
      const sent = JSON.parse(await phone.page.run('JSON.stringify(window.sent)')).filter(([t]) => t >= from);
      const pause = Math.max(0, ...sent.slice(1).map(([t], i) => t - sent[i][0])) / 1000;
      say(`        the camera sent ${sent.length ? sent.at(-1)[1] - sent[0][1] : 0} pictures meanwhile, longest pause ${pause.toFixed(2)} s`);
    }
    await Promise.all(live.map((h) => check(`end the ${h.name} stream`, () => client('POST', `/streams/${h.stream}/end`, {}, h).then(() => ''))));
    await Promise.all(views.map((v) => check(`${v.name}: the page says that it ended`, () => until('"ended"', 20, async () => { const t = await v.page.run('document.body.innerText'); return { done: /ended/i.test(t) && ' ', state: t.replace(/\s+/g, ' ').slice(0, 80) }; }).then(() => ''))));
    await Promise.all(recorded.map((h) => check(`the recording of the ${h.name} stream plays`, async () => {
      const link = await until('MP4', 60, async () => {
        const r = await client('GET', `/rooms/${encodeURIComponent(h.room)}/recordings`, undefined, h);
        const x = (Array.isArray(r) ? r : r.recordings ?? [])[0];
        return { done: x?.status === 'ready' && x.mp4_url, state: x ? `${x.status}, MP4 ${x.mp4_url ? 'there' : 'missing'}` : 'no recording' };
      });
      const file = await fetch(new URL(link, BASE));
      const mp4 = join(out, `${h.name}.mp4`);
      writeFileSync(mp4, Buffer.from(await file.arrayBuffer()));
      const page = await page_of(c);
      await page.open(`${BASE}/_mm/viewer/`); await sleep(500);
      const p = JSON.parse(await page.run(inPage(play, link)));
      if (!(p.at > 1 && p.wide && p.sound && p.pictures > 5)) fail(`plays badly: ${JSON.stringify(p)}`);
      if (p.long < RECORD_FOR - 3) fail(`is only ${p.long.toFixed(1)} s long`);
      const { pictures, hole } = pictureTimes(mp4);
      if (pictures < RECORD_FOR * 10) fail(`has only ${pictures} pictures`);
      if (hole > LONGEST_HOLE) fail(`stands still for ${hole.toFixed(1)} s`);
      const bare = (await fetch(new URL(link, BASE).href.split('?')[0])).status;
      if (bare !== 403) fail(`the file without its signed link answers ${bare}, not 403`);
      return `${p.long.toFixed(1)} s, ${p.wide} wide, ${pictures} pictures, longest hole ${hole.toFixed(2)} s, with sound; refused without its link`;
    })));
  } catch (e) {
    failures++; say(`FAILED  ${e.message}`);
  } finally {
    if (failures > before) {
      for (const v of views) try { writeFileSync(join(out, `${v.name}-at-the-end.png`), await v.page.picture()); } catch { /* the page is gone */ }
      const logs = spawnSync('docker', ['logs', NAME], { encoding: 'utf8', maxBuffer: 1e8 });
      const inside = spawnSync('docker', ['exec', NAME, 'tail', '-n', '40', '/tmp/gateway.log', '/tmp/feed.log'], { encoding: 'utf8' });
      writeFileSync(join(out, 'server.log'), hide(logs.stdout + logs.stderr)); writeFileSync(join(out, 'encoder.log'), hide(inside.stdout + inside.stderr));
      say(`pictures and logs: ${out}`);
    }
    await Promise.all(pages.map((p) => p.close().catch(() => {})));
    spawnSync('docker', ['rm', '-fv', NAME]);
  }
}

const browsers = [];
for (const s of ['SIGINT', 'SIGTERM']) process.on(s, async () => { spawnSync('docker', ['rm', '-fv', NAME]); await Promise.all(browsers.map((b) => b.close())); process.exit(130); });
const [built, ready] = await Promise.all([check('prepare the server image', () => new Promise((ok, no) => {
  const b = spawn('docker', ['build', '-q', '-f', join(here, 'Dockerfile'), '--build-arg', `IMAGE=${opt.image}`, '-t', tag, root], { stdio: ['ignore', 'ignore', 'pipe'] });
  let err = ''; b.stderr.on('data', (d) => (err += d));
  b.on('exit', (code) => (code ? no(new Error(err.trim().split('\n').slice(-4).join(' '))) : ok(opt.image)));
})), opt['live-only'] ? check('Chrome starts', async () => { browsers.push(await chrome()); }) : check('both browsers start and can receive H.264', async () => {
  // One after the other into the list, so that Chrome is the first.
  const [c, f] = [chrome(), firefox()];
  f.catch(() => {});
  browsers.push(await c); browsers.push(await f);
  await Promise.all(browsers.map((b) => hasH264(b, 180)));
})]);
const times = Number(opt.repeat);
let n = 0;
while (built && ready && !failures && n < times) { n++; if (times > 1) say(`---- ${n} of ${times}`); await once(tag, n, browsers); }
await Promise.all(browsers.map((b) => b.close()));
say(failures ? `NOT GOOD: ${failures} failed` : `ALL GOOD, ${n} time${n === 1 ? '' : 's'}`);
process.exit(failures ? 1 : 0);
