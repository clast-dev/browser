// Standalone engine experiment. See docs/recording.md for setup and limits.
const assert = require("node:assert/strict");
const { mkdir, writeFile } = require("node:fs/promises");
const { join } = require("node:path");
const playwright = require("playwright");

const fixture = `
<style>
  body { background: magenta }
  main { position: absolute; top: 60px; width: 240px; height: 120px;
         background: #102030; color: white; font: 16px system-ui }
  span { position: absolute; left: 16px; top: 12px }
  b { position: absolute; left: 180px; top: 60px; width: 40px; height: 40px;
      border-radius: 50%; background: #506070 }
</style>
<main><span>Move to the circle</span><b></b></main>
<script>
  const target = document.querySelector("main");
  target.querySelector("b").onclick = event => {
    if (event.isTrusted) {
      event.target.style.background = "lime";
      target.querySelector("span").textContent = "Clicked";
    }
  };
</script>`;

// Composite in a detached canvas. Input and geometry stay fixed during a read.
async function composite(target, raw) {
  const data = await target.evaluate(async (el, encoded) => {
    const image = new Image();
    image.src = "data:image/png;base64," + encoded;
    await image.decode();
    const canvas = document.createElement("canvas");
    canvas.width = image.width;
    canvas.height = image.height;
    const ctx = canvas.getContext("2d");
    ctx.drawImage(image, 0, 0);
    const box = el.getBoundingClientRect();
    const [x, y] = window.lastPoint;
    ctx.fillStyle = "cyan";
    ctx.arc(x - box.left, y - box.top, 6, 0, 2 * Math.PI);
    ctx.fill();
    return canvas.toDataURL().split(",")[1];
  }, raw.toString("base64"));
  return Buffer.from(data, "base64");
}

// Decode the captured pixels independently of the fixture's event handlers.
async function verify(page, png, x, clicked) {
  const result = await page.evaluate(async ({ data, x }) => {
    const image = new Image();
    image.src = "data:image/png;base64," + data;
    await image.decode();
    const ctx = document.createElement("canvas").getContext("2d");
    ctx.drawImage(image, 0, 0);
    const pixel = (x, y) => Array.from(ctx.getImageData(x, y, 1, 1).data);
    return [image.width, image.height, pixel(0, 0), pixel(239, 119),
            pixel(x, 80), pixel(200, 66)];
  }, { data: png.toString("base64"), x });
  const edge = [16, 32, 48, 255];
  assert.deepEqual(result, [240, 120, edge, edge, [0, 255, 255, 255],
    clicked ? [0, 255, 0, 255] : [80, 96, 112, 255]]);
}

// Pull one frame at a time. Never reacquire a replacement node or fall
// back to the viewport. A cancelled read finishes without yielding its PNG.
async function* capture(target, signal) {
  while (!signal.aborted && await target.evaluate(el => el.isConnected)) {
    const png = await target.screenshot({ timeout: 3000 });
    if (signal.aborted) return;
    yield png;
  }
}

async function run(engine, directory) {
  assert.ok(["webkit", "chromium", "firefox"].includes(engine));
  await mkdir(directory);
  const browser = await playwright[engine].launch();
  try {
    const other = await browser.newPage();
    await other.setContent("<body style='background:red'>Unrelated window");
    const page = await browser.newPage();
    await page.setContent(fixture);
    await page.evaluate(() => {
      addEventListener("pointermove", event => {
        if (event.isTrusted) window.lastPoint = [event.clientX, event.clientY];
      });
    });
    const target = await page.waitForSelector("main");
    const controller = new AbortController();
    const frames = capture(target, controller.signal);
    let still;
    for (let frame = 0; frame < 13; frame++) {
      const left = 40 + Math.min(frame, 6) * 12;
      const x = 24 + Math.min(frame, 11) * 16;
      await target.evaluate((el, left) => el.style.left = left + "px", left);
      await page.mouse.move(left + x, 140);
      if (frame === 12) await page.mouse.click(left + x, 140);
      const { value: raw } = await frames.next();
      if (frame === 6) still = raw;
      if (frame > 6 && frame < 12) assert.ok(still.equals(raw), "page changed for pointer");
      const png = await composite(target, raw);
      await verify(page, png, x, frame === 12);
      await writeFile(join(directory, frame + ".png"), png);
    }
    const pending = frames.next();
    controller.abort();
    assert.equal((await pending).done, true);
    assert.equal((await frames.next()).done, true);

    const restart = capture(target, new AbortController().signal);
    assert.equal((await restart.next()).done, false);
    await target.evaluate(el => el.replaceWith(el.cloneNode(true)));
    assert.equal((await restart.next()).done, true);
    console.log(engine, browser.version(), "13 frames verified, cancelled, target lost");
  } finally {
    await browser.close();
  }
}

run(...process.argv.slice(2)).catch(error => {
  console.error(error);
  process.exitCode = 1;
});
