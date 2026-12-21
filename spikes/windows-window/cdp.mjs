// `state PORT`: what the page on PORT received. `replay PORT`: the probe's
// input calls without a window, then the state.
const [mode, port] = process.argv.slice(2);
const wait = ms => new Promise(r => setTimeout(r, ms));
let url;
for (let i = 0; i < 60 && !url; i++) {
  try { url = (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find(t => t.type === 'page')?.webSocketDebuggerUrl; } catch {}
  if (!url) await wait(200);
}
const ws = new WebSocket(url), waiting = {};
await new Promise(r => ws.onopen = r);
ws.onmessage = e => { const m = JSON.parse(e.data); waiting[m.id]?.(m); };
let id = 0;
const call = (method, params = {}) => new Promise(r => { waiting[++id] = r; ws.send(JSON.stringify({ id, method, params })); });
if (mode === 'replay') {
  await call('Emulation.setFocusEmulationEnabled', { enabled: true });
  await call('Emulation.setDeviceMetricsOverride', { width: 900, height: 558, deviceScaleFactor: 1, mobile: false });
  for (const type of ['mousePressed', 'mouseReleased']) await call('Input.dispatchMouseEvent', { type, x: 150, y: 138, button: 'left', clickCount: 1 });
  await call('Input.insertText', { text: 'abc' });
  await call('Input.dispatchMouseEvent', { type: 'mouseWheel', x: 500, y: 400, deltaX: 0, deltaY: 60 });
  await wait(500);
}
const expression = 'JSON.stringify({n,value:t.value,active:document.activeElement.id,focus:document.hasFocus(),y:scrollY,size:[innerWidth,innerHeight],last:last.slice(-6)})';
const r = await call('Runtime.evaluate', { returnByValue: true, expression });
console.log(mode, r.result.result.value ?? JSON.stringify(r.result));
process.exit(0);
